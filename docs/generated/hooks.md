# Hook checklist

Generated from the `On*` methods of `core/app.go`.

Total: **88** hooks. Ferrobase keeps the observable hook
semantics as typed Rust hooks and drops the goja/JS variants.

| # | Go hook | Ferrobase decision | Status |
|---:|---|---|---|
| 1 | `OnBootstrap` | typed Rust hook | ☐ TODO |
| 2 | `OnBootstrapClear` | typed Rust hook | ☐ TODO |
| 3 | `OnServe` | typed Rust hook | ☐ TODO |
| 4 | `OnTerminate` | typed Rust hook | ☐ TODO |
| 5 | `OnBackupCreate` | typed Rust hook | ☐ TODO |
| 6 | `OnBackupRestore` | typed Rust hook | ☐ TODO |
| 7 | `OnModelValidate` | typed Rust hook | ☐ TODO |
| 8 | `OnModelCreate` | typed Rust hook | ☐ TODO |
| 9 | `OnModelCreateExecute` | typed Rust hook | ☐ TODO |
| 10 | `OnModelAfterCreateSuccess` | typed Rust hook | ☐ TODO |
| 11 | `OnModelAfterCreateError` | typed Rust hook | ☐ TODO |
| 12 | `OnModelUpdate` | typed Rust hook | ☐ TODO |
| 13 | `OnModelUpdateExecute` | typed Rust hook | ☐ TODO |
| 14 | `OnModelAfterUpdateSuccess` | typed Rust hook | ☐ TODO |
| 15 | `OnModelAfterUpdateError` | typed Rust hook | ☐ TODO |
| 16 | `OnModelDelete` | typed Rust hook | ☐ TODO |
| 17 | `OnModelDeleteExecute` | typed Rust hook | ☐ TODO |
| 18 | `OnModelAfterDeleteSuccess` | typed Rust hook | ☐ TODO |
| 19 | `OnModelAfterDeleteError` | typed Rust hook | ☐ TODO |
| 20 | `OnRecordEnrich` | typed Rust hook | ☐ TODO |
| 21 | `OnRecordValidate` | typed Rust hook | ☐ TODO |
| 22 | `OnRecordCreate` | typed Rust hook | ☐ TODO |
| 23 | `OnRecordCreateExecute` | typed Rust hook | ☐ TODO |
| 24 | `OnRecordAfterCreateSuccess` | typed Rust hook | ☐ TODO |
| 25 | `OnRecordAfterCreateError` | typed Rust hook | ☐ TODO |
| 26 | `OnRecordUpdate` | typed Rust hook | ☐ TODO |
| 27 | `OnRecordUpdateExecute` | typed Rust hook | ☐ TODO |
| 28 | `OnRecordAfterUpdateSuccess` | typed Rust hook | ☐ TODO |
| 29 | `OnRecordAfterUpdateError` | typed Rust hook | ☐ TODO |
| 30 | `OnRecordDelete` | typed Rust hook | ☐ TODO |
| 31 | `OnRecordDeleteExecute` | typed Rust hook | ☐ TODO |
| 32 | `OnRecordAfterDeleteSuccess` | typed Rust hook | ☐ TODO |
| 33 | `OnRecordAfterDeleteError` | typed Rust hook | ☐ TODO |
| 34 | `OnCollectionValidate` | typed Rust hook | ☐ TODO |
| 35 | `OnCollectionCreate` | typed Rust hook | ☐ TODO |
| 36 | `OnCollectionCreateExecute` | typed Rust hook | ☐ TODO |
| 37 | `OnCollectionAfterCreateSuccess` | typed Rust hook | ☐ TODO |
| 38 | `OnCollectionAfterCreateError` | typed Rust hook | ☐ TODO |
| 39 | `OnCollectionUpdate` | typed Rust hook | ☐ TODO |
| 40 | `OnCollectionUpdateExecute` | typed Rust hook | ☐ TODO |
| 41 | `OnCollectionAfterUpdateSuccess` | typed Rust hook | ☐ TODO |
| 42 | `OnCollectionAfterUpdateError` | typed Rust hook | ☐ TODO |
| 43 | `OnCollectionDelete` | typed Rust hook | ☐ TODO |
| 44 | `OnCollectionDeleteExecute` | typed Rust hook | ☐ TODO |
| 45 | `OnCollectionAfterDeleteSuccess` | typed Rust hook | ☐ TODO |
| 46 | `OnCollectionAfterDeleteError` | typed Rust hook | ☐ TODO |
| 47 | `OnMailerSend` | typed Rust hook | ☐ TODO |
| 48 | `OnMailerRecordAuthAlertSend` | typed Rust hook | ☐ TODO |
| 49 | `OnMailerRecordPasswordResetSend` | typed Rust hook | ☐ TODO |
| 50 | `OnMailerRecordVerificationSend` | typed Rust hook | ☐ TODO |
| 51 | `OnMailerRecordEmailChangeSend` | typed Rust hook | ☐ TODO |
| 52 | `OnMailerRecordOTPSend` | typed Rust hook | ☐ TODO |
| 53 | `OnRealtimeConnectRequest` | typed Rust hook | ☐ TODO |
| 54 | `OnRealtimeMessageSend` | typed Rust hook | ☐ TODO |
| 55 | `OnRealtimeSubscribeRequest` | typed Rust hook | ☐ TODO |
| 56 | `OnSettingsListRequest` | typed Rust hook | ☐ TODO |
| 57 | `OnSettingsUpdateRequest` | typed Rust hook | ☐ TODO |
| 58 | `OnSettingsReload` | typed Rust hook | ☐ TODO |
| 59 | `OnFileDownloadRequest` | typed Rust hook | ☐ TODO |
| 60 | `OnFileTokenRequest` | typed Rust hook | ☐ TODO |
| 61 | `OnRecordAuthRequest` | typed Rust hook | ☐ TODO |
| 62 | `OnRecordAuthWithPasswordRequest` | typed Rust hook | ☐ TODO |
| 63 | `OnRecordAuthWithOAuth2Request` | typed Rust hook | ☐ TODO |
| 64 | `OnRecordAuthRefreshRequest` | typed Rust hook | ☐ TODO |
| 65 | `OnRecordRequestPasswordResetRequest` | typed Rust hook | ☐ TODO |
| 66 | `OnRecordConfirmPasswordResetRequest` | typed Rust hook | ☐ TODO |
| 67 | `OnRecordRequestVerificationRequest` | typed Rust hook | ☐ TODO |
| 68 | `OnRecordConfirmVerificationRequest` | typed Rust hook | ☐ TODO |
| 69 | `OnRecordRequestEmailChangeRequest` | typed Rust hook | ☐ TODO |
| 70 | `OnRecordConfirmEmailChangeRequest` | typed Rust hook | ☐ TODO |
| 71 | `OnRecordRequestOTPRequest` | typed Rust hook | ☐ TODO |
| 72 | `OnRecordAuthWithOTPRequest` | typed Rust hook | ☐ TODO |
| 73 | `OnRecordsListQuery` | typed Rust hook | ☐ TODO |
| 74 | `OnRecordViewQuery` | typed Rust hook | ☐ TODO |
| 75 | `OnRecordUpdateQuery` | typed Rust hook | ☐ TODO |
| 76 | `OnRecordDeleteQuery` | typed Rust hook | ☐ TODO |
| 77 | `OnRecordsListRequest` | typed Rust hook | ☐ TODO |
| 78 | `OnRecordViewRequest` | typed Rust hook | ☐ TODO |
| 79 | `OnRecordCreateRequest` | typed Rust hook | ☐ TODO |
| 80 | `OnRecordUpdateRequest` | typed Rust hook | ☐ TODO |
| 81 | `OnRecordDeleteRequest` | typed Rust hook | ☐ TODO |
| 82 | `OnCollectionsListRequest` | typed Rust hook | ☐ TODO |
| 83 | `OnCollectionViewRequest` | typed Rust hook | ☐ TODO |
| 84 | `OnCollectionCreateRequest` | typed Rust hook | ☐ TODO |
| 85 | `OnCollectionUpdateRequest` | typed Rust hook | ☐ TODO |
| 86 | `OnCollectionDeleteRequest` | typed Rust hook | ☐ TODO |
| 87 | `OnCollectionsImportRequest` | typed Rust hook | ☐ TODO |
| 88 | `OnBatchRequest` | typed Rust hook | ☐ TODO |
