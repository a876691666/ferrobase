//! Every [`Slot`] maps to a real `AppHooks` field (`Slot::ALL` coverage).
//!
//! The exhaustive `match` is the assertion: a misspelled or missing field name
//! fails to compile, so this test is what keeps [`Slot`] and `AppHooks` in sync
//! as new events are added.
use ferrobase_api::hook_registry::Slot;
use ferrobase_core::{AppHooks, hook_ctx::Ctx};

/// 用穷举 match 触达每个字段——任何一个字段名写错都会编译失败。
fn is_bound(hooks: &AppHooks, slot: Slot) -> bool {
    match slot {
        Slot::Bootstrap => !hooks.on_bootstrap.is_empty(),
        Slot::BootstrapClear => !hooks.on_bootstrap_clear.is_empty(),
        Slot::Terminate => !hooks.on_terminate.is_empty(),
        Slot::SettingsReload => !hooks.on_settings_reload.is_empty(),
        Slot::FilesystemCreate => !hooks.on_filesystem_create.is_empty(),
        Slot::SettingsListRequest => !hooks.on_settings_list_request.is_empty(),
        Slot::SettingsUpdateRequest => !hooks.on_settings_update_request.is_empty(),
        Slot::BackupCreate => !hooks.on_backup_create.is_empty(),
        Slot::BackupRestore => !hooks.on_backup_restore.is_empty(),
        Slot::CollectionCreate => !hooks.on_collection_create.is_empty(),
        Slot::CollectionUpdate => !hooks.on_collection_update.is_empty(),
        Slot::CollectionDelete => !hooks.on_collection_delete.is_empty(),
        Slot::CollectionValidate => !hooks.on_collection_validate.is_empty(),
        Slot::CollectionCreateExecute => !hooks.on_collection_create_execute.is_empty(),
        Slot::CollectionUpdateExecute => !hooks.on_collection_update_execute.is_empty(),
        Slot::CollectionDeleteExecute => !hooks.on_collection_delete_execute.is_empty(),
        Slot::CollectionCreateRequest => !hooks.on_collection_create_request.is_empty(),
        Slot::CollectionUpdateRequest => !hooks.on_collection_update_request.is_empty(),
        Slot::CollectionDeleteRequest => !hooks.on_collection_delete_request.is_empty(),
        Slot::CollectionViewRequest => !hooks.on_collection_view_request.is_empty(),
        Slot::CollectionsListRequest => !hooks.on_collections_list_request.is_empty(),
        Slot::CollectionsImportRequest => !hooks.on_collections_import_request.is_empty(),
        Slot::CollectionAfterCreateSuccess => !hooks.on_collection_after_create_success.is_empty(),
        Slot::CollectionAfterUpdateSuccess => !hooks.on_collection_after_update_success.is_empty(),
        Slot::CollectionAfterDeleteSuccess => !hooks.on_collection_after_delete_success.is_empty(),
        Slot::CollectionAfterCreateError => !hooks.on_collection_after_create_error.is_empty(),
        Slot::CollectionAfterUpdateError => !hooks.on_collection_after_update_error.is_empty(),
        Slot::CollectionAfterDeleteError => !hooks.on_collection_after_delete_error.is_empty(),
        Slot::ModelValidate => !hooks.on_model_validate.is_empty(),
        Slot::ModelCreate => !hooks.on_model_create.is_empty(),
        Slot::ModelCreateExecute => !hooks.on_model_create_execute.is_empty(),
        Slot::ModelAfterCreateSuccess => !hooks.on_model_after_create_success.is_empty(),
        Slot::ModelAfterCreateError => !hooks.on_model_after_create_error.is_empty(),
        Slot::ModelUpdate => !hooks.on_model_update.is_empty(),
        Slot::ModelUpdateExecute => !hooks.on_model_update_execute.is_empty(),
        Slot::ModelAfterUpdateSuccess => !hooks.on_model_after_update_success.is_empty(),
        Slot::ModelAfterUpdateError => !hooks.on_model_after_update_error.is_empty(),
        Slot::ModelDelete => !hooks.on_model_delete.is_empty(),
        Slot::ModelDeleteExecute => !hooks.on_model_delete_execute.is_empty(),
        Slot::ModelAfterDeleteSuccess => !hooks.on_model_after_delete_success.is_empty(),
        Slot::ModelAfterDeleteError => !hooks.on_model_after_delete_error.is_empty(),
        Slot::RecordCreate => !hooks.on_record_create.is_empty(),
        Slot::RecordCreateSuccess => !hooks.on_record_create_success.is_empty(),
        Slot::RecordCreateError => !hooks.on_record_create_error.is_empty(),
        Slot::RecordUpdate => !hooks.on_record_update.is_empty(),
        Slot::RecordUpdateSuccess => !hooks.on_record_update_success.is_empty(),
        Slot::RecordUpdateError => !hooks.on_record_update_error.is_empty(),
        Slot::RecordDelete => !hooks.on_record_delete.is_empty(),
        Slot::RecordDeleteSuccess => !hooks.on_record_delete_success.is_empty(),
        Slot::RecordDeleteError => !hooks.on_record_delete_error.is_empty(),
        Slot::RecordValidate => !hooks.on_record_validate.is_empty(),
        Slot::RecordCreateExecute => !hooks.on_record_create_execute.is_empty(),
        Slot::RecordUpdateExecute => !hooks.on_record_update_execute.is_empty(),
        Slot::RecordDeleteExecute => !hooks.on_record_delete_execute.is_empty(),
        Slot::RecordEnrich => !hooks.on_record_enrich.is_empty(),
        Slot::RecordsListQuery => !hooks.on_records_list_query.is_empty(),
        Slot::RecordViewQuery => !hooks.on_record_view_query.is_empty(),
        Slot::RecordUpdateQuery => !hooks.on_record_update_query.is_empty(),
        Slot::RecordDeleteQuery => !hooks.on_record_delete_query.is_empty(),
        Slot::RecordCreateRequest => !hooks.on_record_create_request.is_empty(),
        Slot::RecordUpdateRequest => !hooks.on_record_update_request.is_empty(),
        Slot::RecordDeleteRequest => !hooks.on_record_delete_request.is_empty(),
        Slot::RecordsListRequest => !hooks.on_records_list_request.is_empty(),
        Slot::RecordViewRequest => !hooks.on_record_view_request.is_empty(),
        Slot::RecordAuthRequest => !hooks.on_record_auth_request.is_empty(),
        Slot::RecordAuthWithPasswordRequest => {
            !hooks.on_record_auth_with_password_request.is_empty()
        }
        Slot::RecordAuthWithOtpRequest => !hooks.on_record_auth_with_otp_request.is_empty(),
        Slot::RecordAuthRefreshRequest => !hooks.on_record_auth_refresh_request.is_empty(),
        Slot::RecordRequestOtpRequest => !hooks.on_record_request_otp_request.is_empty(),
        Slot::RecordRequestPasswordResetRequest => {
            !hooks.on_record_request_password_reset_request.is_empty()
        }
        Slot::RecordRequestVerificationRequest => {
            !hooks.on_record_request_verification_request.is_empty()
        }
        Slot::RecordRequestEmailChangeRequest => {
            !hooks.on_record_request_email_change_request.is_empty()
        }
        Slot::RecordConfirmPasswordResetRequest => {
            !hooks.on_record_confirm_password_reset_request.is_empty()
        }
        Slot::RecordConfirmVerificationRequest => {
            !hooks.on_record_confirm_verification_request.is_empty()
        }
        Slot::RecordConfirmEmailChangeRequest => {
            !hooks.on_record_confirm_email_change_request.is_empty()
        }
        Slot::RecordAuthWithOauth2Request => !hooks.on_record_auth_with_oauth2_request.is_empty(),
        Slot::MailerSend => !hooks.on_mailer_send.is_empty(),
        Slot::MailerRecordPasswordResetSend => {
            !hooks.on_mailer_record_password_reset_send.is_empty()
        }
        Slot::MailerRecordVerificationSend => !hooks.on_mailer_record_verification_send.is_empty(),
        Slot::MailerRecordEmailChangeSend => !hooks.on_mailer_record_email_change_send.is_empty(),
        Slot::MailerRecordOtpSend => !hooks.on_mailer_record_otp_send.is_empty(),
        Slot::MailerRecordAuthAlertSend => !hooks.on_mailer_record_auth_alert_send.is_empty(),
        Slot::BatchRequest => !hooks.on_batch_request.is_empty(),
        Slot::FileDownload => !hooks.on_file_download.is_empty(),
        Slot::FileToken => !hooks.on_file_token.is_empty(),
        Slot::RealtimeConnect => !hooks.on_realtime_connect.is_empty(),
        Slot::RealtimeSubscribe => !hooks.on_realtime_subscribe.is_empty(),
        Slot::RealtimeMessage => !hooks.on_realtime_message.is_empty(),
    }
}

#[test]
fn every_slot_maps_to_a_real_field() {
    let hooks = AppHooks::default();
    for slot in Slot::ALL {
        // 空 hooks：所有槽都应为 false
        assert!(
            !is_bound(&hooks, *slot),
            "{slot:?} 在空 hooks 上不应有 handler"
        );
    }
    let _ = std::marker::PhantomData::<Ctx<'static, ()>>;
    println!("ok: 88 个 Slot 全部映射到真实 AppHooks 字段");
}
