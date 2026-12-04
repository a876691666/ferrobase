//! [`Fixture`]: declare collections, seed auth records and run the server.
//!
//! The fixture is the one-call setup a PocketBase extension test needs:
//!
//! ```no_run
//! use ferrobase_testkit::Fixture;
//!
//! # async fn example() -> Result<(), ferrobase_testkit::FixtureError> {
//! let fixture = Fixture::new()
//!     .await?
//!     .collection("posts", |fields| {
//!         fields.text("title").required().bool("published");
//!     })
//!     .auth_collection("users")
//!     .user("author@example.com", "corpus-password")
//!     .await?;
//! let context = fixture.run().await?;
//!
//! // Every record endpoint of `posts` is public, the server is live and the
//! // superuser token is on the context.
//! let reply = context
//!     .post_json("/api/collections/posts/records", serde_json::json!({"title": "hi"}))
//!     .await;
//! assert_eq!(reply.status, 200);
//! context.shutdown().await;
//! # Ok(())
//! # }
//! ```
//!
//! # What it replaces
//!
//! The audit counts eleven hand-written `login` fixtures, seven
//! `seed_superuser` variants and five `create_auth_collection` copies in
//! `examples/pb-corpus`. The fixture does the same work once:
//!
//! * collections are created through the **real** `POST /api/collections`
//!   endpoint (superuser only), with every access rule set to `""` — the
//!   "public" shortcut that keeps a scenario from failing on an unexpected
//!   `403`;
//! * an existing collection (like the built-in `users`) is patched to public
//!   rules instead of being recreated;
//! * users are registered and logged in through the real HTTP endpoints, so the
//!   password hash and JWT are the production ones;
//! * superusers are seeded exactly like the CLI does (bcrypt hash from the real
//!   signup pipeline, see [`crate::auth::seed_superuser`]).
//!
//! [`Fixture::run`] keeps the app in a temporary directory and starts a
//! [`crate::TestServer`] on an ephemeral loopback port; the returned
//! [`FixtureContext`] owns both and shuts them down cleanly.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::ops::Deref;

use http::{HeaderMap, Method};
use serde_json::{Value, json};

use crate::Reply;
use crate::TestApp;
use crate::TestServer;
use crate::auth::{self, DEFAULT_SUPERUSER_EMAIL, DEFAULT_SUPERUSER_PASSWORD};
use crate::error::{FixtureError, FixtureResult, require_ok};
use crate::multipart::{Multipart, post_multipart};

/// The access rules of a public collection.
///
/// Every fixture collection is created with these, which is what
/// [`crate::Fixture::collection`] promises: no rule means no `403` on the record
/// endpoints, exactly like a collection created from the PocketBase admin UI
/// with the rules left empty.
fn public_rules() -> Value {
    json!({
        "listRule": "",
        "viewRule": "",
        "createRule": "",
        "updateRule": "",
        "deleteRule": "",
    })
}

/// The field list of a collection declared with [`Fixture::collection`].
///
/// Each method appends one PocketBase field JSON object (the flat shape the
/// collections API binds). [`FieldSet::required`] modifies the most recently
/// appended field, so a declaration reads top-to-bottom.
///
/// ```
/// use ferrobase_testkit::FieldSet;
///
/// let mut fields = FieldSet::new();
/// fields
///     .text("title")
///     .required()
///     .bool("published")
///     .select("tags", &["a", "b"], 2);
/// assert_eq!(fields.len(), 3);
/// assert_eq!(fields.fields()[2]["type"], "select");
/// ```
#[derive(Clone, Debug, Default)]
pub struct FieldSet {
    fields: Vec<Value>,
}

impl FieldSet {
    /// Creates an empty field list.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a `text` field.
    pub fn text(&mut self, name: &str) -> &mut Self {
        self.push(json!({ "name": name, "type": "text" }))
    }

    /// Appends a `bool` field.
    pub fn bool(&mut self, name: &str) -> &mut Self {
        self.push(json!({ "name": name, "type": "bool" }))
    }

    /// Appends a `number` field.
    pub fn number(&mut self, name: &str) -> &mut Self {
        self.push(json!({ "name": name, "type": "number" }))
    }

    /// Appends an `email` field.
    pub fn email(&mut self, name: &str) -> &mut Self {
        self.push(json!({ "name": name, "type": "email" }))
    }

    /// Appends a `url` field.
    pub fn url(&mut self, name: &str) -> &mut Self {
        self.push(json!({ "name": name, "type": "url" }))
    }

    /// Appends a `date` field.
    pub fn date(&mut self, name: &str) -> &mut Self {
        self.push(json!({ "name": name, "type": "date" }))
    }

    /// Appends a `json` field.
    pub fn json(&mut self, name: &str) -> &mut Self {
        self.push(json!({ "name": name, "type": "json" }))
    }

    /// Appends a `select` field accepting `values` with `max_select` picks.
    pub fn select(&mut self, name: &str, values: &[&str], max_select: i64) -> &mut Self {
        self.push(json!({
            "name": name,
            "type": "select",
            "values": values,
            "maxSelect": max_select,
        }))
    }

    /// Appends a `file` field allowing up to `max_select` uploads.
    pub fn file(&mut self, name: &str, max_select: i64) -> &mut Self {
        self.push(json!({ "name": name, "type": "file", "maxSelect": max_select }))
    }

    /// Appends a `relation` field pointing at `collection_id`.
    pub fn relation(&mut self, name: &str, collection_id: &str, max_select: i64) -> &mut Self {
        self.push(json!({
            "name": name,
            "type": "relation",
            "collectionId": collection_id,
            "maxSelect": max_select,
        }))
    }

    /// Marks the most recently appended field as required.
    pub fn required(&mut self) -> &mut Self {
        if let Some(field) = self.fields.last_mut() {
            field["required"] = json!(true);
        }
        self
    }

    /// Appends an already shaped PocketBase field object (escape hatch).
    pub fn raw(&mut self, field: Value) -> &mut Self {
        self.push(field)
    }

    /// Number of declared fields.
    #[must_use]
    pub fn len(&self) -> usize {
        self.fields.len()
    }

    /// Whether no field has been declared yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    /// The raw field objects, in declaration order.
    #[must_use]
    pub fn fields(&self) -> &[Value] {
        &self.fields
    }

    fn push(&mut self, field: Value) -> &mut Self {
        self.fields.push(field);
        self
    }
}

/// One auth record seeded by [`Fixture::user`].
#[derive(Clone, Debug)]
pub struct SeededUser {
    /// Email submitted to the real signup endpoint.
    pub email: String,
    /// Collection the record belongs to.
    pub collection: String,
    /// The record JSON returned by `POST /api/collections/{name}/records`.
    pub record: Value,
    /// The auth token returned by `.../auth-with-password`.
    pub token: String,
}

impl SeededUser {
    /// The record id.
    #[must_use]
    pub fn id(&self) -> &str {
        self.record
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }
}

/// A collection declaration collected before [`Fixture::run`].
#[derive(Clone, Debug)]
struct CollectionSpec {
    name: String,
    auth: bool,
    fields: Vec<Value>,
}

/// Boots a test app and declares the setup a corpus scenario needs.
///
/// See the [module docs](self) for the full flow.
#[derive(Debug)]
pub struct Fixture {
    app: TestApp,
    collections: Vec<CollectionSpec>,
    /// Collection the next [`Fixture::user`] signs up in.
    auth_target: Option<String>,
    /// Superuser explicitly declared with [`Fixture::superuser`].
    declared_superuser: Option<String>,
    /// Seeded superuser credentials (email -> password).
    superusers: BTreeMap<String, String>,
    /// Tokens of the seeded superusers (email -> token).
    superuser_tokens: BTreeMap<String, String>,
    users: Vec<SeededUser>,
    applied: bool,
}

impl Fixture {
    /// Boots a default [`TestApp`] (fresh temporary `pb_data`, dev mode).
    ///
    /// # Errors
    ///
    /// Returns the temporary-directory or bootstrap error.
    pub async fn new() -> FixtureResult<Self> {
        let app = TestApp::builder()?.build().await?;
        Ok(Self::from_app(app))
    }

    /// Boots a default [`TestApp`] with `setup` applied to the hooks **before**
    /// bootstrap, the fixture twin of `TestAppBuilder::with_hook_setup`.
    ///
    /// Use it for handlers that capture state (a log, a snapshot map): the
    /// declarative `#[on_*]` attributes cannot capture, and `Fixture::new`
    /// boots immediately, so this is the only fixture entry point that can
    /// register them.
    ///
    /// # Errors
    ///
    /// Returns the temporary-directory, bootstrap or hook error.
    pub async fn with_hooks(
        setup: impl FnOnce(&mut ferrobase_core::AppHooks) + 'static,
    ) -> FixtureResult<Self> {
        let app = TestApp::builder()?.with_hook_setup(setup).build().await?;
        Ok(Self::from_app(app))
    }

    /// Wraps an already bootstrapped app (for example one created by
    /// `boot_with` so the scenario keeps its own hook bindings).
    #[must_use]
    pub fn from_app(app: TestApp) -> Self {
        Self {
            app,
            collections: Vec::new(),
            auth_target: None,
            declared_superuser: None,
            superusers: BTreeMap::new(),
            superuser_tokens: BTreeMap::new(),
            users: Vec::new(),
            applied: false,
        }
    }

    /// The underlying app (usable before [`Fixture::run`]).
    #[must_use]
    pub fn app(&self) -> &TestApp {
        &self.app
    }

    /// Declares a base collection with `configure` supplying its fields.
    ///
    /// The collection is created on the first `await` that needs it
    /// ([`Fixture::user`], [`Fixture::superuser`] or [`Fixture::run`]) through
    /// the real `POST /api/collections` endpoint, with every access rule set to
    /// `""` so the record endpoints stay reachable.
    pub fn collection(mut self, name: &str, configure: impl FnOnce(&mut FieldSet)) -> Self {
        let mut fields = FieldSet::new();
        configure(&mut fields);
        self.collections.push(CollectionSpec {
            name: name.to_owned(),
            auth: false,
            fields: fields.fields,
        });
        self
    }

    /// Declares an auth collection named `name`.
    ///
    /// A new collection is created from PocketBase's own auth scaffold (default
    /// fields, unique `tokenKey`/`email` indexes and fresh token secrets) with
    /// public rules. If the name already exists — the built-in `users`
    /// collection, most commonly — it is patched to public rules instead, and
    /// later [`Fixture::user`] calls target it.
    pub fn auth_collection(mut self, name: &str) -> Self {
        self.collections.push(CollectionSpec {
            name: name.to_owned(),
            auth: true,
            fields: Vec::new(),
        });
        self.auth_target = Some(name.to_owned());
        self
    }

    /// Registers one auth record and logs it in.
    ///
    /// Targets the most recently declared [`Fixture::auth_collection`], or the
    /// built-in `users` collection when none was declared.
    ///
    /// The record is created through `POST /api/collections/{name}/records` (so
    /// the real pipeline hashes the password) and the token comes from
    /// `.../auth-with-password`. `password` must satisfy the target collection's
    /// auth policy: PocketBase's default `password` field requires 8..=71
    /// characters (a shorter one is rejected by the real signup, not silently
    /// padded).
    ///
    /// # Errors
    ///
    /// Propagates collection-creation, signup and login failures.
    pub async fn user(self, email: &str, password: &str) -> FixtureResult<FixtureUser> {
        let target = self
            .auth_target
            .clone()
            .unwrap_or_else(|| "users".to_owned());
        self.user_in(&target, email, password).await
    }

    /// [`Fixture::user`] with an explicit target collection.
    ///
    /// # Errors
    ///
    /// Same conditions as [`Fixture::user`].
    pub async fn user_in(
        mut self,
        collection: &str,
        email: &str,
        password: &str,
    ) -> FixtureResult<FixtureUser> {
        self.ensure_collections().await?;
        let record = auth::register_user(&self.app, collection, email, password).await?;
        let token = auth::login_token(&self.app, collection, email, password).await?;
        let user = SeededUser {
            email: email.to_owned(),
            collection: collection.to_owned(),
            record,
            token,
        };
        self.users.push(user.clone());
        Ok(FixtureUser {
            fixture: self,
            user,
        })
    }

    /// Seeds a `_superusers` record and logs it in.
    ///
    /// The returned token is a real JWT from
    /// `POST /api/collections/_superusers/auth-with-password`. The password is
    /// hashed by the real signup pipeline (see [`crate::auth::seed_superuser`]),
    /// so the superuser collection's password rules apply to `password`.
    ///
    /// # Errors
    ///
    /// Propagates collection-creation, seeding and login failures. Calling this
    /// twice with the same email but a different password is a
    /// [`FixtureError::Configuration`] error.
    pub async fn superuser(
        mut self,
        email: &str,
        password: &str,
    ) -> FixtureResult<FixtureSuperuser> {
        let token = self.ensure_superuser(email, password).await?;
        self.declared_superuser = Some(email.to_owned());
        Ok(FixtureSuperuser {
            fixture: self,
            email: email.to_owned(),
            token,
        })
    }

    /// The users seeded so far.
    #[must_use]
    pub fn users(&self) -> &[SeededUser] {
        &self.users
    }

    /// Applies the pending declarations, seeds the default superuser and starts
    /// the loopback server.
    ///
    /// # Errors
    ///
    /// Returns the collection, seeding, login or listener error.
    pub async fn run(mut self) -> FixtureResult<FixtureContext> {
        self.ensure_collections().await?;
        let token = self.ensure_admin_token().await?;
        let Fixture { app, users, .. } = self;
        let server = TestServer::start(&app).await?;
        let addr = server.addr();
        Ok(FixtureContext {
            server,
            app,
            addr,
            token,
            users,
        })
    }

    /// Seeds (or reuses) one superuser and returns its token.
    async fn ensure_superuser(&mut self, email: &str, password: &str) -> FixtureResult<String> {
        if let Some(seeded) = self.superusers.get(email) {
            if seeded != password {
                return Err(FixtureError::Configuration(format!(
                    "superuser {email:?} is already seeded with a different password"
                )));
            }
            if let Some(token) = self.superuser_tokens.get(email) {
                return Ok(token.clone());
            }
        }
        auth::seed_superuser(&self.app, email, password).await?;
        let token = auth::login_token(&self.app, "_superusers", email, password).await?;
        self.superusers
            .insert(email.to_owned(), password.to_owned());
        self.superuser_tokens
            .insert(email.to_owned(), token.clone());
        Ok(token)
    }

    /// Returns the token used to create collections (and put on the context).
    async fn ensure_admin_token(&mut self) -> FixtureResult<String> {
        let (email, password) = match self.declared_superuser.clone() {
            Some(email) => {
                let password = self
                    .superusers
                    .get(&email)
                    .cloned()
                    .unwrap_or_else(|| DEFAULT_SUPERUSER_PASSWORD.to_owned());
                (email, password)
            }
            None => (
                DEFAULT_SUPERUSER_EMAIL.to_owned(),
                DEFAULT_SUPERUSER_PASSWORD.to_owned(),
            ),
        };
        self.ensure_superuser(&email, &password).await
    }

    /// Creates/patches every declared collection.
    async fn ensure_collections(&mut self) -> FixtureResult<()> {
        if self.applied {
            return Ok(());
        }
        let token = self.ensure_admin_token().await?;
        for spec in std::mem::take(&mut self.collections) {
            self.apply_collection(&spec, &token).await?;
        }
        self.applied = true;
        Ok(())
    }

    /// Creates a new collection or makes an existing one public.
    async fn apply_collection(&self, spec: &CollectionSpec, token: &str) -> FixtureResult<()> {
        if self.app.app().collection(&spec.name).is_some() {
            let path = format!("/api/collections/{}", spec.name);
            let reply = self
                .send(Method::PATCH, &path, Some(public_rules()), Some(token))
                .await?;
            require_ok(reply, "PATCH", &path)?;
            return Ok(());
        }
        let path = "/api/collections";
        let body = self.collection_body(spec, token).await?;
        let reply = self
            .send(Method::POST, path, Some(body), Some(token))
            .await?;
        require_ok(reply, "POST", path)?;
        Ok(())
    }

    /// Builds the `POST /api/collections` body for one declaration.
    ///
    /// Auth collections start from `GET /api/collections/meta/scaffolds`, which
    /// is exactly what the PocketBase dashboard does: the scaffold carries the
    /// default auth fields, the unique `tokenKey`/`email` indexes and the auth
    /// options. Base collections start from a minimal `{name, type}` object and
    /// let the save pipeline add the `id` field.
    async fn collection_body(&self, spec: &CollectionSpec, token: &str) -> FixtureResult<Value> {
        let mut body = if spec.auth {
            let path = "/api/collections/meta/scaffolds";
            let reply = self.send(Method::GET, path, None, Some(token)).await?;
            let reply = require_ok(reply, "GET", path)?;
            let scaffold = reply.json();
            scaffold
                .get("auth")
                .cloned()
                .ok_or_else(|| FixtureError::Missing {
                    what: "auth scaffold",
                    body: scaffold.to_string(),
                })?
        } else {
            json!({ "name": spec.name, "type": "base", "fields": [] })
        };

        if !body.is_object() {
            return Err(FixtureError::Missing {
                what: "collection template object",
                body: body.to_string(),
            });
        }
        if !body.get("fields").is_some_and(Value::is_array) {
            return Err(FixtureError::Missing {
                what: "collection field list",
                body: body.to_string(),
            });
        }
        let object = body.as_object_mut().expect("checked above");
        object.insert("id".to_owned(), json!(""));
        object.insert("name".to_owned(), json!(spec.name));
        object.insert(
            "type".to_owned(),
            json!(if spec.auth { "auth" } else { "base" }),
        );
        object.insert("system".to_owned(), json!(false));
        object.insert("created".to_owned(), json!(""));
        object.insert("updated".to_owned(), json!(""));
        if let Value::Object(rules) = public_rules() {
            for (key, value) in rules {
                object.insert(key, value);
            }
        }
        let fields = object
            .get_mut("fields")
            .and_then(Value::as_array_mut)
            .expect("checked above");
        fields.extend(spec.fields.iter().cloned());
        Ok(body)
    }

    /// Sends one request through the in-process router.
    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        token: Option<&str>,
    ) -> FixtureResult<Reply> {
        let headers = match token {
            Some(token) => auth::auth_headers(token)?,
            None => HeaderMap::new(),
        };
        Ok(self.app.oneshot(method, path, body, headers).await)
    }
}

/// A seeded user plus the fixture needed to keep building.
///
/// Dereferences to [`SeededUser`], so `user.record`, `user.token` and
/// `user.email` read like fields. The chain methods (`collection`, `superuser`,
/// `run`, ...) forward to the owned [`Fixture`], which is why the documented
/// setup reads as one expression.
#[derive(Debug)]
pub struct FixtureUser {
    fixture: Fixture,
    user: SeededUser,
}

impl FixtureUser {
    /// The seeded record, its token and its collection.
    #[must_use]
    pub fn seed(&self) -> &SeededUser {
        &self.user
    }

    /// The fixture, for a call that is not part of the chain.
    #[must_use]
    pub fn fixture(&self) -> &Fixture {
        &self.fixture
    }

    /// Splits the wrapper into the fixture and the seeded user.
    #[must_use]
    pub fn into_parts(self) -> (Fixture, SeededUser) {
        (self.fixture, self.user)
    }

    /// See [`Fixture::collection`].
    #[must_use]
    pub fn collection(mut self, name: &str, configure: impl FnOnce(&mut FieldSet)) -> Self {
        self.fixture = self.fixture.collection(name, configure);
        self
    }

    /// See [`Fixture::auth_collection`].
    #[must_use]
    pub fn auth_collection(mut self, name: &str) -> Self {
        self.fixture = self.fixture.auth_collection(name);
        self
    }

    /// See [`Fixture::user`].
    ///
    /// # Errors
    ///
    /// Same conditions as [`Fixture::user`].
    pub async fn user(self, email: &str, password: &str) -> FixtureResult<FixtureUser> {
        self.fixture.user(email, password).await
    }

    /// See [`Fixture::superuser`].
    ///
    /// # Errors
    ///
    /// Same conditions as [`Fixture::superuser`].
    pub async fn superuser(self, email: &str, password: &str) -> FixtureResult<FixtureSuperuser> {
        self.fixture.superuser(email, password).await
    }

    /// See [`Fixture::run`].
    ///
    /// # Errors
    ///
    /// Same conditions as [`Fixture::run`].
    pub async fn run(self) -> FixtureResult<FixtureContext> {
        self.fixture.run().await
    }
}

impl Deref for FixtureUser {
    type Target = SeededUser;

    fn deref(&self) -> &Self::Target {
        &self.user
    }
}

/// A seeded superuser plus the fixture needed to keep building.
#[derive(Debug)]
pub struct FixtureSuperuser {
    fixture: Fixture,
    /// The superuser email.
    pub email: String,
    /// The real JWT issued by the password-auth endpoint.
    pub token: String,
}

impl FixtureSuperuser {
    /// The fixture, for a call that is not part of the chain.
    #[must_use]
    pub fn fixture(&self) -> &Fixture {
        &self.fixture
    }

    /// Splits the wrapper into the fixture and the token.
    #[must_use]
    pub fn into_parts(self) -> (Fixture, String) {
        (self.fixture, self.token)
    }

    /// See [`Fixture::collection`].
    #[must_use]
    pub fn collection(mut self, name: &str, configure: impl FnOnce(&mut FieldSet)) -> Self {
        self.fixture = self.fixture.collection(name, configure);
        self
    }

    /// See [`Fixture::auth_collection`].
    #[must_use]
    pub fn auth_collection(mut self, name: &str) -> Self {
        self.fixture = self.fixture.auth_collection(name);
        self
    }

    /// See [`Fixture::user`].
    ///
    /// # Errors
    ///
    /// Same conditions as [`Fixture::user`].
    pub async fn user(self, email: &str, password: &str) -> FixtureResult<FixtureUser> {
        self.fixture.user(email, password).await
    }

    /// See [`Fixture::superuser`].
    ///
    /// # Errors
    ///
    /// Same conditions as [`Fixture::superuser`].
    pub async fn superuser(self, email: &str, password: &str) -> FixtureResult<FixtureSuperuser> {
        self.fixture.superuser(email, password).await
    }

    /// See [`Fixture::run`].
    ///
    /// # Errors
    ///
    /// Same conditions as [`Fixture::run`].
    pub async fn run(self) -> FixtureResult<FixtureContext> {
        self.fixture.run().await
    }
}

/// A running fixture: the app, the loopback server and the superuser token.
///
/// The server field is declared before the app so teardown stops accepting
/// connections before the app guard drops; [`FixtureContext::shutdown`] is the
/// deterministic path.
#[derive(Debug)]
pub struct FixtureContext {
    /// The loopback server serving the real router.
    pub server: TestServer,
    /// The bootstrapped app (fresh temporary data directory).
    pub app: TestApp,
    /// Address the server is bound to.
    pub addr: SocketAddr,
    /// Superuser token (the declared superuser, or the default fixture admin).
    pub token: String,
    /// Every user seeded by [`Fixture::user`].
    pub users: Vec<SeededUser>,
}

impl FixtureContext {
    /// Base URL of the loopback server.
    #[must_use]
    pub fn base_url(&self) -> &str {
        self.server.base_url()
    }

    /// Joins `path` onto [`FixtureContext::base_url`].
    #[must_use]
    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url().trim_end_matches('/'))
    }

    /// The seeded user with `email`, if any.
    #[must_use]
    pub fn user(&self, email: &str) -> Option<&SeededUser> {
        self.users.iter().find(|user| user.email == email)
    }

    /// `Authorization` headers for the context's superuser token.
    ///
    /// # Errors
    ///
    /// Returns [`FixtureError::Header`] for an unusable token.
    pub fn auth_headers(&self) -> FixtureResult<HeaderMap> {
        auth::auth_headers(&self.token)
    }

    /// Sends one JSON request through the loopback server.
    ///
    /// # Panics
    ///
    /// Panics if the request fails at the transport layer.
    pub async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        headers: HeaderMap,
    ) -> Reply {
        self.server.request(method, path, body, headers).await
    }

    /// Sends one raw-body request through the loopback server.
    ///
    /// # Panics
    ///
    /// Panics if the request fails at the transport layer.
    pub async fn request_raw(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
        headers: HeaderMap,
    ) -> Reply {
        self.server.request_raw(method, path, body, headers).await
    }

    /// `GET path` as a guest.
    pub async fn get(&self, path: &str) -> Reply {
        self.request(Method::GET, path, None, HeaderMap::new())
            .await
    }

    /// `POST path` with a JSON body, as a guest.
    pub async fn post_json(&self, path: &str, body: Value) -> Reply {
        self.request(Method::POST, path, Some(body), HeaderMap::new())
            .await
    }

    /// `GET path` with the superuser token.
    ///
    /// # Errors
    ///
    /// Returns [`FixtureError::Header`] for an unusable token.
    pub async fn get_authorized(&self, path: &str) -> FixtureResult<Reply> {
        Ok(self
            .request(Method::GET, path, None, self.auth_headers()?)
            .await)
    }

    /// `POST path` with a JSON body and the superuser token.
    ///
    /// # Errors
    ///
    /// Returns [`FixtureError::Header`] for an unusable token.
    pub async fn post_json_authorized(&self, path: &str, body: Value) -> FixtureResult<Reply> {
        Ok(self
            .request(Method::POST, path, Some(body), self.auth_headers()?)
            .await)
    }

    /// Uploads one multipart body as a guest.
    ///
    /// # Errors
    ///
    /// Returns [`FixtureError::Header`] when the generated content type cannot
    /// be a header value.
    pub async fn post_multipart(&self, path: &str, multipart: &Multipart) -> FixtureResult<Reply> {
        post_multipart(&self.server, path, multipart, None).await
    }

    /// Uploads one multipart body with the superuser token.
    ///
    /// # Errors
    ///
    /// Same conditions as [`FixtureContext::post_multipart`].
    pub async fn post_multipart_authorized(
        &self,
        path: &str,
        multipart: &Multipart,
    ) -> FixtureResult<Reply> {
        post_multipart(&self.server, path, multipart, Some(&self.token)).await
    }

    /// Stops the server and fires the app's terminate hook.
    pub async fn shutdown(self) {
        let Self {
            server, mut app, ..
        } = self;
        server.shutdown().await;
        let _ = app.shutdown().await;
    }
}
