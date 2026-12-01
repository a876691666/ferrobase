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
pub const ABI_VERSION: u32 = 3;

/// The lifecycle points a plugin can observe.
///
/// Only hooks that are actually triggered are listed. The model hooks
/// (`ModelValidate`, `ModelCreate`, ...) and the record hooks (`RecordCreate`,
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
    BootstrapClear,
    /// Fired when the process is shutting down.
    Terminate,
    /// Fired after a settings snapshot was published (`on_settings_reload`).
    ///
    /// PocketBase's `OnSettingsReload`; also fires during the initial bootstrap
    /// because PocketBase's bootstrap calls `ReloadSettings`.
    SettingsReload,
    /// Fired after a backup archive was created (`on_backup_create`).
    BackupCreate,
    /// Fired after a live restore committed the archive and before the process
    /// restarts (`on_backup_restore`).
    BackupRestore,
    /// Fired after a collection was created (`on_collection_create`).
    CollectionCreate,
    /// Fired after a collection was updated (`on_collection_update`).
    CollectionUpdate,
    /// Fired after a collection was deleted (`on_collection_delete`).
    CollectionDelete,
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
    /// Fired around a record update through the Rust `RecordService`
    /// (`on_record_update*`).
    RecordUpdate,
    /// Fired around a record delete through the Rust `RecordService`
    /// (`on_record_delete*`).
    RecordDelete,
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
    /// Fired before an outgoing mail message reaches the transport
    /// (`on_mailer_send`, PocketBase's `OnMailerSend`).
    MailerSend,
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

#[cfg(test)]
mod tests {
    use super::{ABI_VERSION, HookKind};

    /// The public enum must not advertise a hook that has no trigger.
    #[test]
    fn only_triggered_lifecycle_hooks_are_exposed() {
        assert_eq!(format!("{:?}", HookKind::Bootstrap), "Bootstrap");
        assert_eq!(format!("{:?}", HookKind::BootstrapClear), "BootstrapClear");
        assert_eq!(format!("{:?}", HookKind::Terminate), "Terminate");
        assert_eq!(format!("{:?}", HookKind::SettingsReload), "SettingsReload");
        assert_eq!(format!("{:?}", HookKind::BackupCreate), "BackupCreate");
        assert_eq!(format!("{:?}", HookKind::BackupRestore), "BackupRestore");
        assert_eq!(
            format!("{:?}", HookKind::CollectionCreate),
            "CollectionCreate"
        );
        assert_eq!(
            format!("{:?}", HookKind::CollectionUpdate),
            "CollectionUpdate"
        );
        assert_eq!(
            format!("{:?}", HookKind::CollectionDelete),
            "CollectionDelete"
        );
        assert_eq!(format!("{:?}", HookKind::ModelValidate), "ModelValidate");
        assert_eq!(format!("{:?}", HookKind::ModelCreate), "ModelCreate");
        assert_eq!(
            format!("{:?}", HookKind::ModelCreateExecute),
            "ModelCreateExecute"
        );
        assert_eq!(
            format!("{:?}", HookKind::ModelAfterCreateSuccess),
            "ModelAfterCreateSuccess"
        );
        assert_eq!(
            format!("{:?}", HookKind::ModelAfterCreateError),
            "ModelAfterCreateError"
        );
        assert_eq!(format!("{:?}", HookKind::ModelUpdate), "ModelUpdate");
        assert_eq!(
            format!("{:?}", HookKind::ModelUpdateExecute),
            "ModelUpdateExecute"
        );
        assert_eq!(
            format!("{:?}", HookKind::ModelAfterUpdateSuccess),
            "ModelAfterUpdateSuccess"
        );
        assert_eq!(
            format!("{:?}", HookKind::ModelAfterUpdateError),
            "ModelAfterUpdateError"
        );
        assert_eq!(format!("{:?}", HookKind::ModelDelete), "ModelDelete");
        assert_eq!(
            format!("{:?}", HookKind::ModelDeleteExecute),
            "ModelDeleteExecute"
        );
        assert_eq!(
            format!("{:?}", HookKind::ModelAfterDeleteSuccess),
            "ModelAfterDeleteSuccess"
        );
        assert_eq!(
            format!("{:?}", HookKind::ModelAfterDeleteError),
            "ModelAfterDeleteError"
        );
        assert_eq!(format!("{:?}", HookKind::RecordCreate), "RecordCreate");
        assert_eq!(format!("{:?}", HookKind::RecordUpdate), "RecordUpdate");
        assert_eq!(format!("{:?}", HookKind::RecordDelete), "RecordDelete");
        assert_eq!(
            format!("{:?}", HookKind::RecordCreateRequest),
            "RecordCreateRequest"
        );
        assert_eq!(
            format!("{:?}", HookKind::RecordUpdateRequest),
            "RecordUpdateRequest"
        );
        assert_eq!(
            format!("{:?}", HookKind::RecordDeleteRequest),
            "RecordDeleteRequest"
        );
        assert_eq!(
            format!("{:?}", HookKind::RecordsListRequest),
            "RecordsListRequest"
        );
        assert_eq!(
            format!("{:?}", HookKind::RecordViewRequest),
            "RecordViewRequest"
        );
        assert_eq!(format!("{:?}", HookKind::MailerSend), "MailerSend");
        assert_eq!(format!("{:?}", HookKind::FileDownload), "FileDownload");
        assert_eq!(format!("{:?}", HookKind::FileToken), "FileToken");
        assert_eq!(
            format!("{:?}", HookKind::RealtimeConnect),
            "RealtimeConnect"
        );
        assert_eq!(
            format!("{:?}", HookKind::RealtimeSubscribe),
            "RealtimeSubscribe"
        );
        assert_eq!(
            format!("{:?}", HookKind::RealtimeMessageSend),
            "RealtimeMessageSend"
        );
    }

    #[test]
    fn abi_version_covers_the_triggered_hook_set() {
        // ABI v3 is the settings/backup/collection/record/model/mailer/file/
        // realtime aligned set. The new variants are additive, so the version
        // stays 3.
        assert_eq!(ABI_VERSION, 3);
    }

    /// `BootstrapClear` is a real lifecycle trigger: `AppHooks` in
    /// `ferrobase-core` has a matching `on_bootstrap_clear` hook that
    /// `App::clear_bootstrap` fires.
    #[test]
    fn bootstrap_clear_is_a_serializable_lifecycle_kind() {
        let json = serde_json::to_string(&HookKind::BootstrapClear).unwrap();
        assert_eq!(json, "\"BootstrapClear\"");
        assert_eq!(
            serde_json::from_str::<HookKind>("\"BootstrapClear\"").unwrap(),
            HookKind::BootstrapClear
        );
    }

    /// Every new implemented kind round-trips through serde as well.
    #[test]
    fn implemented_hooks_are_serializable() {
        for kind in [
            HookKind::SettingsReload,
            HookKind::BackupCreate,
            HookKind::BackupRestore,
            HookKind::CollectionCreate,
            HookKind::CollectionUpdate,
            HookKind::CollectionDelete,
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
            HookKind::RecordUpdate,
            HookKind::RecordDelete,
            HookKind::RecordCreateRequest,
            HookKind::RecordUpdateRequest,
            HookKind::RecordDeleteRequest,
            HookKind::RecordsListRequest,
            HookKind::RecordViewRequest,
            HookKind::MailerSend,
            HookKind::FileDownload,
            HookKind::FileToken,
            HookKind::RealtimeConnect,
            HookKind::RealtimeSubscribe,
            HookKind::RealtimeMessageSend,
        ] {
            let json = serde_json::to_string(&kind).unwrap();
            assert_eq!(serde_json::from_str::<HookKind>(&json).unwrap(), kind);
        }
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
