//! jsvm-boundary scenarios: `pb_hooks/*.js` rewritten against native Rust hooks.
//!
//! PocketBase extensions in this group were written for the `jsvm` plugin
//! (`pb_hooks/*.js`, embedded goja). Ferrobase has **no JavaScript runtime**
//! (ADR 0007), so a row here is not a port: it is the same extension logic
//! written against Ferrobase's own Rust API, and the language boundary is
//! stated in every file header (`boundary: JavaScript runtime (ADR 0007); Rust
//! equivalent below`).
//!
//! # What the rows prove
//!
//! Each scenario boots the real application, registers the Rust counterpart of
//! the JS binding, drives the real HTTP router and asserts the
//! PocketBase-observable outcome (status, envelope, record state, hook order).
//! Where the JS capability has no Ferrobase counterpart at all, the header says
//! `unsupported:<missing>` instead of inventing one; the report lists those
//! explicitly.
//!
//! # Harness
//!
//! Route rows reuse the `routes-middleware` group harness
//! ([`RouteTest`]): the real `ServerBuilder` router on an ephemeral loopback
//! port, so the production middleware chain (CORS, auth-token loading, rate
//! limiting) is under test. Hook-only rows use [`crate::boot_with`] and the
//! in-process [`ferrobase_testkit::TestApp`]. The superuser / auth-record
//! seeding helpers are reused from the same group as well, so the login path
//! is the real `/auth-with-password` endpoint everywhere.
//!
//! # Stored-file fixtures
//!
//! Two rows (`js-018`, `js-020`) need a record file. The corpus package has no
//! `ferrobase-files` dependency, so [`seed_record_with_file`] writes the bytes
//! where local storage reads them (`<data_dir>/storage/<collection>/<record>/`)
//! and inserts the row directly; the download/thumbnail pipeline under test is
//! the real one.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use ferrobase_core::events::RecordRequestOtpRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{AppHooks, ChainEvent, Error};
use ferrobase_schema::{AuthOptions, Collection, Field};
use ferrobase_testkit::TestApp;

pub(crate) use crate::boot_with;
pub(crate) use crate::create_base;
pub(crate) use crate::scenarios::lifecycle_transaction::start_server;
pub(crate) use crate::scenarios::routes_middleware::{
    CORPUS_PASSWORD, RouteTest, SUPERUSER_EMAIL, SUPERUSER_ID, find_first_string, hmac_sha256_hex,
    seed_auth_user, seed_superuser,
};
pub(crate) use ferrobase_api::ApiError;
pub(crate) use ferrobase_api::server::{Response, RouteAuth, RouteContext};
pub(crate) use http::StatusCode;
pub(crate) use serde_json::{Value, json};

/// Applies `configure` to the built-in `users` collection's auth options.
///
/// OTP is disabled on the system collection by default; a scenario enables
/// exactly the method it exercises and saves through the real collection
/// pipeline, so the auth handlers read the configured value at request time.
pub(crate) async fn configure_users(app: &TestApp, configure: impl FnOnce(&mut AuthOptions)) {
    let mut collection = (*app.app().collection("users").expect("users collection")).clone();
    let old = collection.clone();
    configure(
        collection
            .options
            .as_auth_mut()
            .expect("users is an auth collection"),
    );
    app.app()
        .save_collection(&mut collection, Some(&old))
        .await
        .expect("save the users collection");
}

/// Creates a public auth collection with extra `fields`.
///
/// This is the "auth collection created from the admin UI" fixture: every rule
/// is the empty string (public), including `authRule`, and the extra fields
/// carry the extension's own columns (for example a `disabled` flag).
pub(crate) async fn create_auth_collection_with(
    app: &TestApp,
    name: &str,
    fields: Vec<Field>,
) -> Arc<Collection> {
    let mut collection = Collection::new_auth(name);
    // The auth-record seeding helpers insert PocketBase's `created`/`updated`
    // system columns, so the collection must declare them like the admin-UI
    // "new auth collection" flow does.
    collection.ensure_timestamps();
    for field in fields {
        collection.add_field(field);
    }
    collection.create_rule = Some(String::new());
    collection.update_rule = Some(String::new());
    collection.delete_rule = Some(String::new());
    collection.list_rule = Some(String::new());
    collection.view_rule = Some(String::new());
    if let Ok(options) = collection.options.as_auth_mut() {
        options.auth_rule = Some(String::new());
    }
    app.app()
        .save_collection(&mut collection, None)
        .await
        .expect("save the scenario auth collection");
    app.app()
        .collection(name)
        .expect("the saved auth collection is cached")
}

/// Runs one `UPDATE ... SET <column> = ?1 WHERE id = ?2` on the main database.
///
/// Test-side fixture plumbing: the corpus package has no bcrypt/seed helper for
/// extension columns, so a scenario flips a flag the extension hook would read.
pub(crate) async fn set_column(app: &TestApp, table: &str, column: &str, id: &str, value: &str) {
    let sql = format!("UPDATE `{table}` SET `{column}` = ?1 WHERE `id` = ?2");
    let value = value.to_owned();
    let id = id.to_owned();
    app.app()
        .db()
        .with_write(move |connection| {
            connection.execute(&sql, [value.as_str(), id.as_str()])?;
            Ok(())
        })
        .await
        .expect("update the scenario column");
}

/// Reads the first integer column of the first row with one bound parameter.
///
/// Boolean columns are stored as SQLite integers (`1`/`0`), so reading one as
/// a string fails with `InvalidColumnType`; this is the typed counterpart of
/// [`find_first_string`] for flag assertions.
pub(crate) async fn find_first_i64(
    app: &ferrobase_core::App,
    sql: &str,
    param: &str,
) -> Option<i64> {
    let sql = sql.to_owned();
    let param = param.to_owned();
    app.db()
        .with_conn(move |connection| {
            connection.query_row(&sql, [param.as_str()], |row| row.get::<_, i64>(0))
        })
        .await
        .ok()
}

/// `$security.equal`: constant-time string comparison.
///
/// PocketBase's JS binding is `subtle.ConstantTimeCompare`; the Rust
/// equivalent is a byte fold so a mismatch never short-circuits on the first
/// differing byte.
pub(crate) fn security_equal(left: &str, right: &str) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.bytes()
        .zip(right.bytes())
        .fold(0_u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

/// Logs a record in over a loopback server and returns the auth token.
///
/// The loopback counterpart of [`RouteTest::login`], for scenarios that boot
/// their app with [`crate::boot_with`] and serve it through
/// [`start_server`].
pub(crate) async fn login_over_http(
    base_url: &str,
    collection: &str,
    identity: &str,
    password: &str,
) -> String {
    let reply = ferrobase_testkit::request(
        base_url,
        http::Method::POST,
        &format!("/api/collections/{collection}/auth-with-password"),
        Some(json!({ "identity": identity, "password": password })),
        http::HeaderMap::new(),
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "login response: {}",
        reply.text()
    );
    reply.json()["token"]
        .as_str()
        .expect("auth response carries a token")
        .to_owned()
}

/// `Authorization: Bearer <token>` headers for a loopback request.
pub(crate) fn auth_header(token: &str) -> http::HeaderMap {
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::AUTHORIZATION,
        http::HeaderValue::from_str(&format!("Bearer {token}"))
            .expect("a JWT is a valid header value"),
    );
    headers
}

/// One generated OTP: `(identity, plaintext code)`.
pub(crate) type OtpLog = Arc<Mutex<Vec<(String, String)>>>;

/// Captures the generated plaintext of every OTP request.
///
/// Stateful: the log lives on the struct, so it binds through the generated
/// `*_with_instance` function.
pub(crate) struct OtpRequestCaptureHook {
    log: OtpLog,
}

#[ferrobase_hook_derive::hook(
    module = "jsvm-boundary",
    RecordRequestOtpRequest,
    tags = ["users"]
)]
impl Hook<RecordRequestOtpRequestEvent> for OtpRequestCaptureHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordRequestOtpRequestEvent>) -> Result<(), Error> {
        let entry = (
            ctx.event().identity.clone().unwrap_or_default(),
            ctx.event().password.clone().unwrap_or_default(),
        );
        self.log.lock().expect("otp log").push(entry);
        ctx.next().await
    }
}

/// Binds `on_record_request_otp_request` to capture the generated code.
///
/// PocketBase's `OnRecordRequestOTPRequest` fires after the lookup and code
/// generation, before the `_otps` row and the mail; the capture is how a
/// scenario learns the plaintext the delivery channel would have carried.
pub(crate) fn capture_otp_requests(hooks: &mut AppHooks, log: OtpLog) {
    otp_request_capture_hook_with_instance_record_request_otp_request(
        hooks,
        OtpRequestCaptureHook { log },
    );
}

/// Skips the real mail transport (no `sendmail` in CI) for every rendered mail.
pub(crate) fn skip_mails(hooks: &mut AppHooks) {
    hooks.on_mailer_send.bind(|event| {
        event.skip_send = true;
        Box::pin(async move { event.next().await })
    });
}

/// Registers a record through the real signup endpoint and returns the row.
pub(crate) async fn register_user(
    app: &TestApp,
    collection: &str,
    email: &str,
    password: &str,
) -> Value {
    let reply = crate::post_json(
        app,
        &format!("/api/collections/{collection}/records"),
        json!({ "email": email, "password": password, "passwordConfirm": password }),
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "signup response: {}",
        reply.text()
    );
    reply.json()
}

/// Adds one field to an existing collection through the real schema pipeline.
pub(crate) async fn add_field(app: &TestApp, name: &str, field: Field) {
    let old = app
        .app()
        .collection(name)
        .expect("the collection is cached");
    let mut collection = (*old).clone();
    collection.add_field(field);
    app.app()
        .save_collection(&mut collection, Some(&old))
        .await
        .expect("save the extended collection");
}

/// A loopback OAuth2 provider the production client can actually call.
///
/// The same fixture the `auth-family` group uses: the real
/// `/auth-with-oauth2` handler performs its two provider calls against this
/// server, so the scenario never stubs the auth flow itself.
pub(crate) struct MockOAuth2Provider {
    /// Bound loopback address (`http://127.0.0.1:<port>`).
    pub base_url: String,
    task: tokio::task::JoinHandle<()>,
}

impl MockOAuth2Provider {
    /// Starts the provider; `display_name` is included in the user-info payload
    /// when set.
    pub(crate) async fn start(display_name: Option<&str>) -> Self {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind the mock OAuth2 provider");
        let addr = listener.local_addr().expect("mock provider address");
        let user = match display_name {
            Some(name) => json!({
                "id": "provider-user-1",
                "email": "oauth@corpus.local",
                "name": name,
            }),
            None => json!({
                "id": "provider-user-1",
                "email": "oauth@corpus.local",
            }),
        };
        let user_body = user.to_string();
        let user_groups = json!({
            "id": "provider-user-1",
            "email": "oauth@corpus.local",
            "groups": ["admins"],
        })
        .to_string();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let user_body = user_body.clone();
                let user_groups = user_groups.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut request = Vec::new();
                    let mut chunk = [0_u8; 1024];
                    let head_end = loop {
                        let read = match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => read,
                        };
                        request.extend_from_slice(&chunk[..read]);
                        if let Some(index) =
                            request.windows(4).position(|window| window == b"\r\n\r\n")
                        {
                            break index + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&request[..head_end]).to_ascii_lowercase();
                    let content_length = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    while request.len() < head_end + content_length {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(read) => request.extend_from_slice(&chunk[..read]),
                        }
                    }
                    let body = if head.starts_with("post /token") {
                        json!({
                            "access_token": "corpus-access-token",
                            "token_type": "Bearer",
                        })
                        .to_string()
                    } else if head.starts_with("get /user-groups") {
                        user_groups
                    } else if head.starts_with("get /user") {
                        user_body
                    } else {
                        String::from("{}")
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\n\
                         Content-Type: application/json\r\n\
                         Content-Length: {}\r\n\
                         Connection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        Self {
            base_url: format!("http://{addr}"),
            task,
        }
    }

    /// A config whose user-info call returns the group claim (js-017).
    pub(crate) fn provider_config_with_groups(&self) -> ferrobase_schema::OAuth2ProviderConfig {
        let mut config = self.provider_config();
        config.user_info_url = format!("{}/user-groups", self.base_url);
        config
    }

    /// A `facebook` provider config pointing at this mock.
    pub(crate) fn provider_config(&self) -> ferrobase_schema::OAuth2ProviderConfig {
        ferrobase_schema::OAuth2ProviderConfig {
            pkce: None,
            name: "facebook".to_owned(),
            client_id: "corpus-client-id".to_owned(),
            client_secret: "corpus-client-secret".to_owned(),
            auth_url: format!("{}/authorize", self.base_url),
            token_url: format!("{}/token", self.base_url),
            user_info_url: format!("{}/user", self.base_url),
            display_name: String::new(),
            extra: serde_json::Map::new(),
        }
    }
}

impl Drop for MockOAuth2Provider {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Absolute path of one stored record file (`<data_dir>/storage/<key>`).
///
/// This is the local `fileblob` layout `ferrobase-files` reads, so a test
/// fixture can place bytes without depending on the storage crate.
pub(crate) fn storage_file_path(
    app: &TestApp,
    collection_id: &str,
    record_id: &str,
    filename: &str,
) -> PathBuf {
    app.data_dir()
        .join("storage")
        .join(collection_id)
        .join(record_id)
        .join(filename)
}

/// Seeds one record whose file field points at bytes written into storage.
///
/// Returns the cached collection. The bytes have no `.attrs` sidecar, which is
/// the supported "store written by another tool" case: the content type is
/// derived from the file extension.
pub(crate) async fn seed_record_with_file(
    app: &TestApp,
    collection: &str,
    record_id: &str,
    field: &str,
    filename: &str,
    bytes: &[u8],
) -> Arc<Collection> {
    let collection = app
        .app()
        .collection(collection)
        .expect("the saved collection is cached");
    let path = storage_file_path(app, &collection.id, record_id, filename);
    std::fs::create_dir_all(path.parent().expect("stored file has a parent"))
        .expect("create the storage directory");
    std::fs::write(&path, bytes).expect("write the stored file fixture");

    let table = collection.name.clone();
    // `create_base` keeps PocketBase's default base schema (id + the declared
    // fields only; `created`/`updated` are not injected), so the fixture row
    // carries just the id and the file name.
    let sql = format!("INSERT INTO `{table}` (`id`, `{field}`) VALUES (?1, ?2)");
    let record_id = record_id.to_owned();
    let filename = filename.to_owned();
    app.app()
        .db()
        .with_write(move |connection| {
            connection.execute(&sql, [record_id.as_str(), filename.as_str()])?;
            Ok(())
        })
        .await
        .expect("insert the record-file fixture");
    collection
}

/// A valid 32×32 RGB PNG generated for this corpus, hex-encoded.
///
/// The download handler only generates thumbnails for image content types, and
/// the corpus package has no image-encoder dependency, so the fixture bytes are
/// committed here as data.
pub(crate) const PNG_32X32_HEX: &str = "89504e470d0a1a0a0000000d4948445200000020000000200802000000fc18eda3000006ca4944415478da15d511dbc6201886e11787e170180e87e1300c87e17078e1300cc3611886e1300c87c3f0dbb71fd0d9f1743ff77ebf1fc30ff163fc31fd903fe61fcb0ff563fda17f981fdb0ffb63ff71fce0c7f9c3fdf03fc28feb47fc917ee41fe5c7fda3fe683f9e1fef8ffee3f71b1806c4c038300dc8817960195003eb801e3003db801dd8078e0106ce0137e007c2c0351007d2401e2803f7401d6803cfc03bd0870f100c0221180593400a66c122508255a00546b009ac60171c0204a7c009bc20082e411424411614c12da882267804afa08b0f181946c4c838328dc8917964195123eb881e3123db881dd9478e1146ce1137e247c2c8351247d2481e2923f7481d6923cfc83bd2c70f981826c4c438314dc8897962995013eb849e3013db849dd8278e0926ce0937e127c2c4351127d2449e2813f7449d6813cfc43bd1a70f900c1221192593444a66c922519255a22546b249ac64971c1224a7c449bc24482e499424499614c92da992267924afa4cb0f981966c4cc3833cdc8997966995133eb8c9e3133db8c9dd9678e1966ce1937e367c2cc351367d24c9e2933f74c9d6933cfcc3bd3e70f581816c4c2b8302dc885796159500beb825e300bdb825dd8178e0516ce05b7e017c2c2b51017d2425e280bf7425d680bcfc2bbd0970f500c0aa1181593422a66c5a2508a55a11546b129ac62571c0a14a7c229bc22282e455424455614c5ada88aa67814afa2ab0f581956c4cab832adc895796559512beb8a5e312bdb8a5dd9578e1556ce15b7e257c2cab51257d24a5e292bf74a5d692bcfcabbd2d70fd00c1aa1193593466a66cda2519a55a33546b369ac66d71c1a34a7c669bc26682e4dd4244dd614cdada99aa67934afa6eb0f300c0661180d93411a66c3625086d5a00dc6b019ac61371c060ca7c119bc21182e433424433614c36da88666780cafa19b0fd81836c4c6b8316dc88d7963d9501beb86de301bdb86ddd8378e0d36ce0db7e137c2c6b51137d246de281bf746dd681bcfc6bbd1b70fb00c1661192d93455a66cb625196d5a22dc6b259ac65b71c162ca7c559bc25582e4bb4244bb614cb6da99666792cafa5db0fd81976c4ceb833edc89d7967d9513beb8ede313bdb8eddd9778e1d76ce1db7e377c2ceb51377d24ede293bf74edd693bcfcebbd3f70f38180ec4c178301dc883f960395007eb813e3007db813dd80f8e030ece0377e00fc2c175100fd2413e2807f7413d6807cfc17bd08f0ff82fe0af22bf12fb6ae62b826f55bf65fae2fe05f28bccf7a8dfd8bfc17c57ff0effff4e70e021c00511126428704385060fbcd0bfdfc7ef64381127e3c974224fe693e5449dac27fac49c6c27f6643f39ceffe3cf1377e24fc2c975124fd2493e2927f7493d6927cfc97bd2cf0f700c0ee1181d93433a66c7e2508ed5a11dc6b139ac63771ceefff2a7c339bc23382e477424477614c7eda88ee6781cafa3bb0ff00c1ee1193d93477a66cfe2519ed5a33dc6b379ac67f71cfe7f34a7c779bc27782e4ff4244ff614cfeda99ee6793cafa7fb0f080c01111803534006e6c012508135a00326b0056c600f1ce17ff067c0057c2004ae400ca4400e94c01da8811678026fa0870fb8182ec4c578315dc88bf962b95017eb85be3017db85bdd82f8eebff59cf0b77e12fc2c575112fd245be2817f745bd6817cfc57bd1af0f880c11111923534446e6c812519135a22326b2456c648f1cf13f3467c4457c2444ae488ca4488e94c81da9911679226fa4c70f480c09911813534226e6c492508935a11326b1256c624f1ce93f9267c2257c2224ae444ca4444e94c49da8899678126fa2a70fc80c19911933534666e6cc92519935a33326b3656c66cf1cf93ff067c6657c2664ae4ccca44cce94cc9da9999679326fa6e70f280c0551180b534116e6c2525085b5a00ba6b0156c612f1ce57f9dce822bf842285c855848855c2885bb500badf014de422f1f7033dc889bf166ba9137f3cd72a36ed61b7d636eb61b7bb3df1cf7ffb29e37eec6df849beb26dea49b7c536eee9b7ad36e9e9bf7a6df1f50192aa23256a68aaccc95a5a22a6b45574c65abd8ca5e39ea7f159c1557f19550b92ab1922ab9522a77a5565ae5a9bc955e3fa0313444636c4c0dd9981b4b4335d6866e98c6d6b08dbd71b4ffa2391baee11ba1713562233572a334ee466db4c6d3781bbd7dc0c3f0201ec687e9413ecc0fcb837a581ff48379d81eecc3fe703cff35763eb807ff101eae87f8901ef24379b81fea437b781ede87fe7cc0cbf0225ec697e945becc2fcb8b7a595ff48b79d95eeccbfe72bcff2579beb817ff125eae97f8925ef24b79b95fea4b7b795ede97fe7e4067e888ced8993ab23377968eeaac1ddd319dad633b7be7e8ff157c765cc77742e7eac44eeae44ee9dc9dda699da7f3767ae70f340ae04caea639350000000049454e44ae426082";

/// Decodes [`PNG_32X32_HEX`] into bytes.
pub(crate) fn png_32x32() -> Vec<u8> {
    hex::decode(PNG_32X32_HEX).expect("the PNG fixture is valid hex")
}

/// Scenario modules, one file per manifest id.
///
/// The dashes in the ids are not valid Rust module names, so each module is
/// mounted explicitly by path; the file stem stays equal to the manifest id for
/// the corpus index.
#[path = "js-001.rs"]
mod js_001;
#[path = "js-002.rs"]
mod js_002;
#[path = "js-003.rs"]
mod js_003;
#[path = "js-004.rs"]
mod js_004;
#[path = "js-005.rs"]
mod js_005;
#[path = "js-006.rs"]
mod js_006;
#[path = "js-007.rs"]
mod js_007;
#[path = "js-008.rs"]
mod js_008;
#[path = "js-009.rs"]
mod js_009;
#[path = "js-010.rs"]
mod js_010;
#[path = "js-011.rs"]
mod js_011;
#[path = "js-012.rs"]
mod js_012;
#[path = "js-013.rs"]
mod js_013;
#[path = "js-014.rs"]
mod js_014;
#[path = "js-015.rs"]
mod js_015;
#[path = "js-016.rs"]
mod js_016;
#[path = "js-017.rs"]
mod js_017;
#[path = "js-018.rs"]
mod js_018;
#[path = "js-019.rs"]
mod js_019;
#[path = "js-020.rs"]
mod js_020;
#[path = "js-021.rs"]
mod js_021;
#[path = "js-022.rs"]
mod js_022;
#[path = "js-023.rs"]
mod js_023;
#[path = "js-024.rs"]
mod js_024;
#[path = "js-025.rs"]
mod js_025;
#[path = "js-026.rs"]
mod js_026;
#[path = "js-027.rs"]
mod js_027;
#[path = "spec_jsvm_001.rs"]
mod spec_jsvm_001;
#[path = "spec_jsvm_002.rs"]
mod spec_jsvm_002;
#[path = "spec_jsvm_003.rs"]
mod spec_jsvm_003;
#[path = "spec_jsvm_004.rs"]
mod spec_jsvm_004;
