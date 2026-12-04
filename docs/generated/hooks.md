# Hook checklist

Generated from the `On*` methods of `core/app.go`.

Total: **88** hooks. Ferrobase keeps the observable hook
semantics as typed Rust hooks and drops the goja/JS variants. All 88 are now
wired: 87 `AppHooks` slots plus `OnServe` on `ServerBuilder`; `HookKind` exposes
88 additive kinds (ABI v3) with `name`/`pb_name`/`is_tagged`, and
`AppHooks::is_bound`/`bound_kinds` report the taken slots.

The request-level, model, query, mailer and file/realtime-connect events run on the handler chain
(`AsyncHook::trigger_chain*`): `event.next().await` runs the default logic and
the rest of the chain, and returning without it skips the default
(PocketBase's `e.Next()`). The lifecycle slots and the observe-only
before/success/error slots carry no default and no cursor. Request-domain
events also carry `event.request()`
(`RequestContext`: method/path/query/headers/cookies/remote IP/body
`json<T>()`/uploads/KV) and the `set_json`/`set_text`/`set_html`/`set_xml`/
`set_blob`/`set_stream`/`set_file`/`set_no_content`/`set_redirect` response
helpers; the record query hooks carry the built `SelectQuery` and the
pocketbase-shaped `resolver()`; every event exposes `app()`.

| # | Go hook | Ferrobase decision | Status |
|---:|---|---|---|
| 1 | `OnBootstrap` | typed Rust hook | ✅ wired |
| 2 | `OnBootstrapClear` | typed Rust hook | ✅ wired |
| 3 | `OnServe` | typed Rust hook | ✅ wired |
| 4 | `OnTerminate` | typed Rust hook | ✅ wired |
| 5 | `OnBackupCreate` | typed Rust hook | ✅ wired |
| 6 | `OnBackupRestore` | typed Rust hook | ✅ wired |
| 7 | `OnModelValidate` | typed Rust hook | ✅ wired |
| 8 | `OnModelCreate` | typed Rust hook | ✅ wired |
| 9 | `OnModelCreateExecute` | typed Rust hook | ✅ wired |
| 10 | `OnModelAfterCreateSuccess` | typed Rust hook | ✅ wired |
| 11 | `OnModelAfterCreateError` | typed Rust hook | ✅ wired |
| 12 | `OnModelUpdate` | typed Rust hook | ✅ wired |
| 13 | `OnModelUpdateExecute` | typed Rust hook | ✅ wired |
| 14 | `OnModelAfterUpdateSuccess` | typed Rust hook | ✅ wired |
| 15 | `OnModelAfterUpdateError` | typed Rust hook | ✅ wired |
| 16 | `OnModelDelete` | typed Rust hook | ✅ wired |
| 17 | `OnModelDeleteExecute` | typed Rust hook | ✅ wired |
| 18 | `OnModelAfterDeleteSuccess` | typed Rust hook | ✅ wired |
| 19 | `OnModelAfterDeleteError` | typed Rust hook | ✅ wired |
| 20 | `OnRecordEnrich` | typed Rust hook | ✅ wired |
| 21 | `OnRecordValidate` | typed Rust hook | ✅ wired |
| 22 | `OnRecordCreate` | typed Rust hook | ✅ wired |
| 23 | `OnRecordCreateExecute` | typed Rust hook | ✅ wired |
| 24 | `OnRecordAfterCreateSuccess` | typed Rust hook | ✅ wired |
| 25 | `OnRecordAfterCreateError` | typed Rust hook | ✅ wired |
| 26 | `OnRecordUpdate` | typed Rust hook | ✅ wired |
| 27 | `OnRecordUpdateExecute` | typed Rust hook | ✅ wired |
| 28 | `OnRecordAfterUpdateSuccess` | typed Rust hook | ✅ wired |
| 29 | `OnRecordAfterUpdateError` | typed Rust hook | ✅ wired |
| 30 | `OnRecordDelete` | typed Rust hook | ✅ wired |
| 31 | `OnRecordDeleteExecute` | typed Rust hook | ✅ wired |
| 32 | `OnRecordAfterDeleteSuccess` | typed Rust hook | ✅ wired |
| 33 | `OnRecordAfterDeleteError` | typed Rust hook | ✅ wired |
| 34 | `OnCollectionValidate` | typed Rust hook | ✅ wired |
| 35 | `OnCollectionCreate` | typed Rust hook | ✅ wired |
| 36 | `OnCollectionCreateExecute` | typed Rust hook | ✅ wired |
| 37 | `OnCollectionAfterCreateSuccess` | typed Rust hook | ✅ wired |
| 38 | `OnCollectionAfterCreateError` | typed Rust hook | ✅ wired |
| 39 | `OnCollectionUpdate` | typed Rust hook | ✅ wired |
| 40 | `OnCollectionUpdateExecute` | typed Rust hook | ✅ wired |
| 41 | `OnCollectionAfterUpdateSuccess` | typed Rust hook | ✅ wired |
| 42 | `OnCollectionAfterUpdateError` | typed Rust hook | ✅ wired |
| 43 | `OnCollectionDelete` | typed Rust hook | ✅ wired |
| 44 | `OnCollectionDeleteExecute` | typed Rust hook | ✅ wired |
| 45 | `OnCollectionAfterDeleteSuccess` | typed Rust hook | ✅ wired |
| 46 | `OnCollectionAfterDeleteError` | typed Rust hook | ✅ wired |
| 47 | `OnMailerSend` | typed Rust hook | ✅ wired |
| 48 | `OnMailerRecordAuthAlertSend` | typed Rust hook | ✅ wired |
| 49 | `OnMailerRecordPasswordResetSend` | typed Rust hook | ✅ wired |
| 50 | `OnMailerRecordVerificationSend` | typed Rust hook | ✅ wired |
| 51 | `OnMailerRecordEmailChangeSend` | typed Rust hook | ✅ wired |
| 52 | `OnMailerRecordOTPSend` | typed Rust hook | ✅ wired |
| 53 | `OnRealtimeConnectRequest` | typed Rust hook | ✅ wired |
| 54 | `OnRealtimeMessageSend` | typed Rust hook | ✅ wired |
| 55 | `OnRealtimeSubscribeRequest` | typed Rust hook | ✅ wired |
| 56 | `OnSettingsListRequest` | typed Rust hook | ✅ wired |
| 57 | `OnSettingsUpdateRequest` | typed Rust hook | ✅ wired |
| 58 | `OnSettingsReload` | typed Rust hook | ✅ wired |
| 59 | `OnFileDownloadRequest` | typed Rust hook | ✅ wired |
| 60 | `OnFileTokenRequest` | typed Rust hook | ✅ wired |
| 61 | `OnRecordAuthRequest` | typed Rust hook | ✅ wired |
| 62 | `OnRecordAuthWithPasswordRequest` | typed Rust hook | ✅ wired |
| 63 | `OnRecordAuthWithOAuth2Request` | typed Rust hook | ✅ wired |
| 64 | `OnRecordAuthRefreshRequest` | typed Rust hook | ✅ wired |
| 65 | `OnRecordRequestPasswordResetRequest` | typed Rust hook | ✅ wired |
| 66 | `OnRecordConfirmPasswordResetRequest` | typed Rust hook | ✅ wired |
| 67 | `OnRecordRequestVerificationRequest` | typed Rust hook | ✅ wired |
| 68 | `OnRecordConfirmVerificationRequest` | typed Rust hook | ✅ wired |
| 69 | `OnRecordRequestEmailChangeRequest` | typed Rust hook | ✅ wired |
| 70 | `OnRecordConfirmEmailChangeRequest` | typed Rust hook | ✅ wired |
| 71 | `OnRecordRequestOTPRequest` | typed Rust hook | ✅ wired |
| 72 | `OnRecordAuthWithOTPRequest` | typed Rust hook | ✅ wired |
| 73 | `OnRecordsListQuery` | typed Rust hook | ✅ wired |
| 74 | `OnRecordViewQuery` | typed Rust hook | ✅ wired |
| 75 | `OnRecordUpdateQuery` | typed Rust hook | ✅ wired |
| 76 | `OnRecordDeleteQuery` | typed Rust hook | ✅ wired |
| 77 | `OnRecordsListRequest` | typed Rust hook | ✅ wired |
| 78 | `OnRecordViewRequest` | typed Rust hook | ✅ wired |
| 79 | `OnRecordCreateRequest` | typed Rust hook | ✅ wired |
| 80 | `OnRecordUpdateRequest` | typed Rust hook | ✅ wired |
| 81 | `OnRecordDeleteRequest` | typed Rust hook | ✅ wired |
| 82 | `OnCollectionsListRequest` | typed Rust hook | ✅ wired |
| 83 | `OnCollectionViewRequest` | typed Rust hook | ✅ wired |
| 84 | `OnCollectionCreateRequest` | typed Rust hook | ✅ wired |
| 85 | `OnCollectionUpdateRequest` | typed Rust hook | ✅ wired |
| 86 | `OnCollectionDeleteRequest` | typed Rust hook | ✅ wired |
| 87 | `OnCollectionsImportRequest` | typed Rust hook | ✅ wired |
| 88 | `OnBatchRequest` | typed Rust hook | ✅ wired |
