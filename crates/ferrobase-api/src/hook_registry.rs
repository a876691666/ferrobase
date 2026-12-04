//! Declarative hook registry: slots, declarations and selectors.
//!
//! A `#[hook(module = "...", Slot)]` block expands to a [`HookDecl`] constant.
//! Declarations are collected per module (the module reports a `&[&HookDecl]`)
//! and installed by a [`Selector`], so "what runs in this test" is a readable
//! line of code rather than a side effect of the whole binary's `inventory`.
//!
//! # Collection is global, assembly is explicit
//!
//! `inventory` collects every declaration in the binary, so "install
//! everything" *is* reachable — the no-arg [`AppInstallExt::install_all`] and
//! its `install_module(_under)` siblings do exactly that for the application
//! layer, where one call in `main` is the point. What is **not** automatic is
//! assembly at construction time: `App::new` installs nothing, both here and on
//! the older [`crate::decl`] path (`HookRegistration` plus its free
//! [`crate::decl::install_all`], a separate inventory that never runs on its
//! own). An install is always an explicit call, which is what keeps the
//! documented "install twice binds twice" contract true.
//!
//! Tests still must not use the no-arg entry points: the `pb-corpus` crate runs
//! 400+ scenarios in one test binary, so an implicit "install everything" would
//! leak handlers between tests. They call
//! [`AppInstallExt::install_hooks`] with the declarations they own and a
//! [`Selector`], which is what makes per-test isolation possible.
//!
//! # Why `module` is required and spelled out
//!
//! The module name drives batch installation (`install_module("audit")` and its
//! `::`-aware subset form). `module_path!()` was rejected for it: the value is
//! `crate::module` inside a library but drops the crate name inside a test
//! binary, so the same scenario would need two different selectors.

use ferrobase_core::{App, AppHooks};

use crate::route_decl::RouteReport;

/// One bindable slot of [`AppHooks`].
///
/// The variant names are the CamelCase form of the field names, so
/// `RecordCreateSuccess` maps to `AppHooks::on_record_create_success`. The
/// macro derives the field from the variant, which keeps this enum the single
/// place a slot is named.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Slot {
    Bootstrap,
    BootstrapClear,
    Terminate,
    SettingsReload,
    FilesystemCreate,
    SettingsListRequest,
    SettingsUpdateRequest,
    BackupCreate,
    BackupRestore,
    CollectionCreate,
    CollectionUpdate,
    CollectionDelete,
    CollectionValidate,
    CollectionCreateExecute,
    CollectionUpdateExecute,
    CollectionDeleteExecute,
    CollectionCreateRequest,
    CollectionUpdateRequest,
    CollectionDeleteRequest,
    CollectionViewRequest,
    CollectionsListRequest,
    CollectionsImportRequest,
    CollectionAfterCreateSuccess,
    CollectionAfterUpdateSuccess,
    CollectionAfterDeleteSuccess,
    CollectionAfterCreateError,
    CollectionAfterUpdateError,
    CollectionAfterDeleteError,
    ModelValidate,
    ModelCreate,
    ModelCreateExecute,
    ModelAfterCreateSuccess,
    ModelAfterCreateError,
    ModelUpdate,
    ModelUpdateExecute,
    ModelAfterUpdateSuccess,
    ModelAfterUpdateError,
    ModelDelete,
    ModelDeleteExecute,
    ModelAfterDeleteSuccess,
    ModelAfterDeleteError,
    RecordCreate,
    RecordCreateSuccess,
    RecordCreateError,
    RecordUpdate,
    RecordUpdateSuccess,
    RecordUpdateError,
    RecordDelete,
    RecordDeleteSuccess,
    RecordDeleteError,
    RecordValidate,
    RecordCreateExecute,
    RecordUpdateExecute,
    RecordDeleteExecute,
    RecordEnrich,
    RecordsListQuery,
    RecordViewQuery,
    RecordUpdateQuery,
    RecordDeleteQuery,
    RecordCreateRequest,
    RecordUpdateRequest,
    RecordDeleteRequest,
    RecordsListRequest,
    RecordViewRequest,
    RecordAuthRequest,
    RecordAuthWithPasswordRequest,
    RecordAuthWithOtpRequest,
    RecordAuthRefreshRequest,
    RecordRequestOtpRequest,
    RecordRequestPasswordResetRequest,
    RecordRequestVerificationRequest,
    RecordRequestEmailChangeRequest,
    RecordConfirmPasswordResetRequest,
    RecordConfirmVerificationRequest,
    RecordConfirmEmailChangeRequest,
    RecordAuthWithOauth2Request,
    MailerSend,
    MailerRecordPasswordResetSend,
    MailerRecordVerificationSend,
    MailerRecordEmailChangeSend,
    MailerRecordOtpSend,
    MailerRecordAuthAlertSend,
    BatchRequest,
    FileDownload,
    FileToken,
    RealtimeConnect,
    RealtimeSubscribe,
    RealtimeMessage,
}

impl Slot {
    /// Every slot, in declaration order.
    ///
    /// Kept as a literal so a newly added `AppHooks` field fails a test until it
    /// is listed here and in the variant switch.
    pub const ALL: &'static [Slot] = &[
        Slot::Bootstrap,
        Slot::BootstrapClear,
        Slot::Terminate,
        Slot::SettingsReload,
        Slot::FilesystemCreate,
        Slot::SettingsListRequest,
        Slot::SettingsUpdateRequest,
        Slot::BackupCreate,
        Slot::BackupRestore,
        Slot::CollectionCreate,
        Slot::CollectionUpdate,
        Slot::CollectionDelete,
        Slot::CollectionValidate,
        Slot::CollectionCreateExecute,
        Slot::CollectionUpdateExecute,
        Slot::CollectionDeleteExecute,
        Slot::CollectionCreateRequest,
        Slot::CollectionUpdateRequest,
        Slot::CollectionDeleteRequest,
        Slot::CollectionViewRequest,
        Slot::CollectionsListRequest,
        Slot::CollectionsImportRequest,
        Slot::CollectionAfterCreateSuccess,
        Slot::CollectionAfterUpdateSuccess,
        Slot::CollectionAfterDeleteSuccess,
        Slot::CollectionAfterCreateError,
        Slot::CollectionAfterUpdateError,
        Slot::CollectionAfterDeleteError,
        Slot::ModelValidate,
        Slot::ModelCreate,
        Slot::ModelCreateExecute,
        Slot::ModelAfterCreateSuccess,
        Slot::ModelAfterCreateError,
        Slot::ModelUpdate,
        Slot::ModelUpdateExecute,
        Slot::ModelAfterUpdateSuccess,
        Slot::ModelAfterUpdateError,
        Slot::ModelDelete,
        Slot::ModelDeleteExecute,
        Slot::ModelAfterDeleteSuccess,
        Slot::ModelAfterDeleteError,
        Slot::RecordCreate,
        Slot::RecordCreateSuccess,
        Slot::RecordCreateError,
        Slot::RecordUpdate,
        Slot::RecordUpdateSuccess,
        Slot::RecordUpdateError,
        Slot::RecordDelete,
        Slot::RecordDeleteSuccess,
        Slot::RecordDeleteError,
        Slot::RecordValidate,
        Slot::RecordCreateExecute,
        Slot::RecordUpdateExecute,
        Slot::RecordDeleteExecute,
        Slot::RecordEnrich,
        Slot::RecordsListQuery,
        Slot::RecordViewQuery,
        Slot::RecordUpdateQuery,
        Slot::RecordDeleteQuery,
        Slot::RecordCreateRequest,
        Slot::RecordUpdateRequest,
        Slot::RecordDeleteRequest,
        Slot::RecordsListRequest,
        Slot::RecordViewRequest,
        Slot::RecordAuthRequest,
        Slot::RecordAuthWithPasswordRequest,
        Slot::RecordAuthWithOtpRequest,
        Slot::RecordAuthRefreshRequest,
        Slot::RecordRequestOtpRequest,
        Slot::RecordRequestPasswordResetRequest,
        Slot::RecordRequestVerificationRequest,
        Slot::RecordRequestEmailChangeRequest,
        Slot::RecordConfirmPasswordResetRequest,
        Slot::RecordConfirmVerificationRequest,
        Slot::RecordConfirmEmailChangeRequest,
        Slot::RecordAuthWithOauth2Request,
        Slot::MailerSend,
        Slot::MailerRecordPasswordResetSend,
        Slot::MailerRecordVerificationSend,
        Slot::MailerRecordEmailChangeSend,
        Slot::MailerRecordOtpSend,
        Slot::MailerRecordAuthAlertSend,
        Slot::BatchRequest,
        Slot::FileDownload,
        Slot::FileToken,
        Slot::RealtimeConnect,
        Slot::RealtimeSubscribe,
        Slot::RealtimeMessage,
    ];

    /// The `AppHooks` field, i.e. the snake_case variant name.
    #[must_use]
    pub fn field(self) -> &'static str {
        match self {
            Slot::Bootstrap => "on_bootstrap",
            Slot::BootstrapClear => "on_bootstrap_clear",
            Slot::Terminate => "on_terminate",
            Slot::SettingsReload => "on_settings_reload",
            Slot::FilesystemCreate => "on_filesystem_create",
            Slot::SettingsListRequest => "on_settings_list_request",
            Slot::SettingsUpdateRequest => "on_settings_update_request",
            Slot::BackupCreate => "on_backup_create",
            Slot::BackupRestore => "on_backup_restore",
            Slot::CollectionCreate => "on_collection_create",
            Slot::CollectionUpdate => "on_collection_update",
            Slot::CollectionDelete => "on_collection_delete",
            Slot::CollectionValidate => "on_collection_validate",
            Slot::CollectionCreateExecute => "on_collection_create_execute",
            Slot::CollectionUpdateExecute => "on_collection_update_execute",
            Slot::CollectionDeleteExecute => "on_collection_delete_execute",
            Slot::CollectionCreateRequest => "on_collection_create_request",
            Slot::CollectionUpdateRequest => "on_collection_update_request",
            Slot::CollectionDeleteRequest => "on_collection_delete_request",
            Slot::CollectionViewRequest => "on_collection_view_request",
            Slot::CollectionsListRequest => "on_collections_list_request",
            Slot::CollectionsImportRequest => "on_collections_import_request",
            Slot::CollectionAfterCreateSuccess => "on_collection_after_create_success",
            Slot::CollectionAfterUpdateSuccess => "on_collection_after_update_success",
            Slot::CollectionAfterDeleteSuccess => "on_collection_after_delete_success",
            Slot::CollectionAfterCreateError => "on_collection_after_create_error",
            Slot::CollectionAfterUpdateError => "on_collection_after_update_error",
            Slot::CollectionAfterDeleteError => "on_collection_after_delete_error",
            Slot::ModelValidate => "on_model_validate",
            Slot::ModelCreate => "on_model_create",
            Slot::ModelCreateExecute => "on_model_create_execute",
            Slot::ModelAfterCreateSuccess => "on_model_after_create_success",
            Slot::ModelAfterCreateError => "on_model_after_create_error",
            Slot::ModelUpdate => "on_model_update",
            Slot::ModelUpdateExecute => "on_model_update_execute",
            Slot::ModelAfterUpdateSuccess => "on_model_after_update_success",
            Slot::ModelAfterUpdateError => "on_model_after_update_error",
            Slot::ModelDelete => "on_model_delete",
            Slot::ModelDeleteExecute => "on_model_delete_execute",
            Slot::ModelAfterDeleteSuccess => "on_model_after_delete_success",
            Slot::ModelAfterDeleteError => "on_model_after_delete_error",
            Slot::RecordCreate => "on_record_create",
            Slot::RecordCreateSuccess => "on_record_create_success",
            Slot::RecordCreateError => "on_record_create_error",
            Slot::RecordUpdate => "on_record_update",
            Slot::RecordUpdateSuccess => "on_record_update_success",
            Slot::RecordUpdateError => "on_record_update_error",
            Slot::RecordDelete => "on_record_delete",
            Slot::RecordDeleteSuccess => "on_record_delete_success",
            Slot::RecordDeleteError => "on_record_delete_error",
            Slot::RecordValidate => "on_record_validate",
            Slot::RecordCreateExecute => "on_record_create_execute",
            Slot::RecordUpdateExecute => "on_record_update_execute",
            Slot::RecordDeleteExecute => "on_record_delete_execute",
            Slot::RecordEnrich => "on_record_enrich",
            Slot::RecordsListQuery => "on_records_list_query",
            Slot::RecordViewQuery => "on_record_view_query",
            Slot::RecordUpdateQuery => "on_record_update_query",
            Slot::RecordDeleteQuery => "on_record_delete_query",
            Slot::RecordCreateRequest => "on_record_create_request",
            Slot::RecordUpdateRequest => "on_record_update_request",
            Slot::RecordDeleteRequest => "on_record_delete_request",
            Slot::RecordsListRequest => "on_records_list_request",
            Slot::RecordViewRequest => "on_record_view_request",
            Slot::RecordAuthRequest => "on_record_auth_request",
            Slot::RecordAuthWithPasswordRequest => "on_record_auth_with_password_request",
            Slot::RecordAuthWithOtpRequest => "on_record_auth_with_otp_request",
            Slot::RecordAuthRefreshRequest => "on_record_auth_refresh_request",
            Slot::RecordRequestOtpRequest => "on_record_request_otp_request",
            Slot::RecordRequestPasswordResetRequest => "on_record_request_password_reset_request",
            Slot::RecordRequestVerificationRequest => "on_record_request_verification_request",
            Slot::RecordRequestEmailChangeRequest => "on_record_request_email_change_request",
            Slot::RecordConfirmPasswordResetRequest => "on_record_confirm_password_reset_request",
            Slot::RecordConfirmVerificationRequest => "on_record_confirm_verification_request",
            Slot::RecordConfirmEmailChangeRequest => "on_record_confirm_email_change_request",
            Slot::RecordAuthWithOauth2Request => "on_record_auth_with_oauth2_request",
            Slot::MailerSend => "on_mailer_send",
            Slot::MailerRecordPasswordResetSend => "on_mailer_record_password_reset_send",
            Slot::MailerRecordVerificationSend => "on_mailer_record_verification_send",
            Slot::MailerRecordEmailChangeSend => "on_mailer_record_email_change_send",
            Slot::MailerRecordOtpSend => "on_mailer_record_otp_send",
            Slot::MailerRecordAuthAlertSend => "on_mailer_record_auth_alert_send",
            Slot::BatchRequest => "on_batch_request",
            Slot::FileDownload => "on_file_download",
            Slot::FileToken => "on_file_token",
            Slot::RealtimeConnect => "on_realtime_connect",
            Slot::RealtimeSubscribe => "on_realtime_subscribe",
            Slot::RealtimeMessage => "on_realtime_message",
        }
    }
}

/// One declared handler.
pub struct HookDecl {
    /// The handler type name, used by `Selector::id` and diagnostics.
    ///
    /// It names the handler, not the declaration: a stacked `impl` emits one
    /// declaration per slot and every one of them carries this same id.
    pub id: &'static str,
    /// Grouping name, e.g. `"audit"` or `"audit::smtp"`.
    pub module: &'static str,
    /// The slot this handler binds to.
    pub slot: Slot,
    /// PocketBase collection/custom tags.
    pub tags: &'static [&'static str],
    /// PocketBase `Handler.Priority`; lower runs first.
    pub priority: i32,
    /// Binds a handler built from [`Default`], or `None` for a handler that
    /// owns business state.
    ///
    /// `Some` only when the declaration opted into `#[hook(..., default)]`.
    /// Without it the handler is stateful: its instance has no meaningful
    /// default, so it is bound through the generated
    /// `<type>_with_instance(hooks, instance)` instead of the selector path.
    ///
    /// The macro cannot detect `Default` on its own, and a `Some` here forces
    /// the bound at const-definition time — which is exactly why stateful
    /// handlers made the whole declaration fail to compile before this split.
    ///
    /// Takes only the registry: `&App` and `&mut AppHooks` both live in `App`,
    /// so holding one of each at the same time is not allowed.
    pub install: Option<fn(&mut AppHooks)>,
    /// Binds a handler whose configuration is read from the app.
    ///
    /// This is the `build =` arm: the design's
    /// `#[hook(..., build = Self::from_app)]`. It exists as a separate field
    /// from [`Self::install`] because a handler built from the app needs
    /// `&App`, while `install` only has `&mut AppHooks` — and both borrow the
    /// same `App`.
    ///
    /// `Some` only when the declaration opted into `build =`. Mutually
    /// exclusive with `install`.
    pub build: Option<&'static dyn ErasedBuild>,
}

impl std::fmt::Debug for HookDecl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `build` is a trait object without `Debug`, and it carries no useful
        // runtime state — whether one is present is the informative part.
        f.debug_struct("HookDecl")
            .field("id", &self.id)
            .field("module", &self.module)
            .field("slot", &self.slot)
            .field("tags", &self.tags)
            .field("priority", &self.priority)
            .field("install", &self.install.is_some())
            .field("build", &self.build.is_some())
            .finish()
    }
}

/// Binds one handler whose instance comes from the running app.
///
/// Implemented by the code `#[hook(..., build = path)]` generates. The name is
/// "erased" because the macro's implementation closes over the concrete event
/// type, which [`HookDecl`] cannot name — it is a type-level detail, not a
/// runtime one.
///
/// # Why this exists at all
///
/// `App` owns `hooks` as an `Arc<AppHooks>`, so reading the app and mutating
/// the registry cannot overlap. The two steps are therefore sequenced inside
/// one call: read, then write. Doing it the other way round is what makes
/// `install` unable to host `build =`.
pub trait ErasedBuild: Send + Sync {
    /// Reads `app` to build the instance, then binds it.
    fn bind(&self, app: &mut App);
}

// The declarative macro submits every `#[hook]` declaration here, so the
// argument-free `install_all` can enumerate them at link time. Collection is
// global by design; *assembly* is what `Selector` decides, which keeps tests
// isolated — each `App` gets only what it asked for.
inventory::collect!(HookDecl);

/// Union two optional dimension lists for [`Selector::or`].
///
/// A side that leaves the dimension open contributes nothing to restrict, so
/// the other side's values stand alone — that is what makes
/// `Selector::all().or(Selector::module("a"))` mean "everything", not
/// "nothing". When both sides constrain the dimension the values are unioned,
/// so either alternative matches.
fn union<T: PartialEq>(left: Option<Vec<T>>, right: Option<Vec<T>>) -> Option<Vec<T>> {
    match (left, right) {
        (None, right) => right,
        (left, None) => left,
        (Some(mut left), Some(right)) => {
            for value in right {
                if !left.contains(&value) {
                    left.push(value);
                }
            }
            Some(left)
        }
    }
}

/// How a [`Selector`] treats a module name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModuleMatch {
    /// The module is exactly this string.
    Exact(&'static str),
    /// The module is this string or one of its `::` descendants.
    Under(&'static str),
}

/// A filter over [`HookDecl`]s.
///
/// Every dimension is optional; an unset dimension does not filter. Multiple
/// dimensions are ANDed, and multiple values inside one dimension are ORed.
#[derive(Clone, Debug, Default)]
pub struct Selector {
    modules: Option<Vec<ModuleMatch>>,
    ids: Option<Vec<&'static str>>,
    slots: Option<Vec<Slot>>,
    tags: Option<Vec<&'static str>>,
    /// Set only by [`Selector::none`]. Without it, "match nothing" has to be
    /// spelled as an empty `ids` set, which also closes that dimension — so
    /// `none().or(x)` would match nothing instead of matching `x`. Carrying the
    /// intent explicitly makes `none` the identity of `or`, which is what the
    /// doc has always claimed.
    never: bool,
}

impl Selector {
    /// Narrow to declarations matching **both** selectors.
    ///
    /// A [`Selector`] is a conjunction over the dimensions it constrains, so
    /// `and` is satisfied by taking each dimension's constraint from whichever
    /// side sets it. `module("audit").and(tag("posts"))` therefore matches only
    /// `audit` declarations carrying `posts` — the two dimensions are
    /// independent, which is why no value needs to be intersected.
    ///
    /// The one case that does need care is a dimension both sides constrain:
    /// the alternatives are unioned, because a declaration satisfying either
    /// list satisfies that dimension. Combined with the per-dimension AND this
    /// is exactly "both selectors match".
    ///
    /// ```ignore
    /// let audit_posts = Selector::module("audit").and(Selector::tag("posts"));
    /// ```
    #[must_use]
    pub fn and(self, other: Self) -> Self {
        // `none` annihilates here: nothing can satisfy it.
        if self.never || other.never {
            return Self::none();
        }
        Self {
            modules: union(self.modules, other.modules),
            ids: union(self.ids, other.ids),
            slots: union(self.slots, other.slots),
            tags: union(self.tags, other.tags),
            never: false,
        }
    }

    /// Widen to declarations matching **either** selector, dimension by
    /// dimension.
    ///
    /// `or` is how "module A or module B" is expressed: a [`Selector`] holds
    /// one list per dimension, so two modules are two alternatives rather than
    /// an intersection.
    ///
    /// It composes **within** a dimension only. `module("audit").or(tag("posts"))`
    /// narrows to declarations that are in `audit` **and** carry `posts`,
    /// because a declaration must satisfy every dimension a selector
    /// constrains — the same reason [`and`](Self::and) is an intersection. Use
    /// two separate selectors and install twice when the intent really is
    /// "either a module or a tag".
    #[must_use]
    pub fn or(self, other: Self) -> Self {
        // `none` is the identity here, so it cannot be folded into the union:
        // its empty sets would close every dimension instead of opening them.
        if self.never {
            return other;
        }
        if other.never {
            return self;
        }
        Self {
            modules: union(self.modules, other.modules),
            ids: union(self.ids, other.ids),
            slots: union(self.slots, other.slots),
            tags: union(self.tags, other.tags),
            never: false,
        }
    }

    /// Matches every declaration.
    #[must_use]
    pub fn all() -> Self {
        Self::default()
    }

    /// Matches nothing, and is the identity of [`Self::or`]:
    /// `none().or(x)` matches exactly what `x` matches.
    #[must_use]
    pub fn none() -> Self {
        Self {
            never: true,
            ..Self::default()
        }
    }

    /// Matches one module exactly.
    #[must_use]
    pub fn module(name: &'static str) -> Self {
        Self {
            modules: Some(vec![ModuleMatch::Exact(name)]),
            ..Self::default()
        }
    }

    /// Matches one module and its `::` descendants.
    ///
    /// The `::` boundary is what keeps `audit` from matching `auditx`.
    #[must_use]
    pub fn module_under(prefix: &'static str) -> Self {
        Self {
            modules: Some(vec![ModuleMatch::Under(prefix)]),
            ..Self::default()
        }
    }

    /// Matches every declaration of one handler.
    ///
    /// `id` is the handler **type** name, not a per-declaration key. A stacked
    /// declaration — one `impl` carrying several `#[hook]` attributes — emits
    /// one declaration per slot and all of them share the id, so this selector
    /// picks up **every** slot of that handler rather than one of them.
    /// Combine it with [`Self::slot`] to narrow to a single slot.
    #[must_use]
    pub fn id(id: &'static str) -> Self {
        Self {
            ids: Some(vec![id]),
            ..Self::default()
        }
    }

    /// Matches one slot.
    #[must_use]
    pub fn slot(slot: Slot) -> Self {
        Self {
            slots: Some(vec![slot]),
            ..Self::default()
        }
    }

    /// Matches declarations carrying one tag.
    #[must_use]
    pub fn tag(tag: &'static str) -> Self {
        Self {
            tags: Some(vec![tag]),
            ..Self::default()
        }
    }

    /// Adds a module condition (ORed with any existing module condition).
    #[must_use]
    pub fn or_module(mut self, name: &'static str) -> Self {
        // Widening, exactly like [`Self::or`]: a `none()` seed must stop being
        // "match nothing" or this would differ from `none().or(module(name))`.
        self.never = false;
        self.modules
            .get_or_insert_with(Vec::new)
            .push(ModuleMatch::Exact(name));
        self
    }

    /// Whether any dimension other than `module` is constrained.
    ///
    /// Routes carry no slot, tag or id, so a selector that sets one of those can
    /// never match a route; the route installer uses this to reject such a
    /// selector instead of silently ignoring the extra dimensions.
    #[must_use]
    pub fn constrains_non_module_dimensions(&self) -> bool {
        self.ids.is_some() || self.slots.is_some() || self.tags.is_some()
    }

    /// Whether `decl` passes every set dimension.
    #[must_use]
    pub fn matches(&self, decl: &HookDecl) -> bool {
        if self.never {
            return false;
        }
        if let Some(modules) = &self.modules
            && !modules.iter().any(|rule| module_matches(decl.module, rule))
        {
            return false;
        }
        if let Some(ids) = &self.ids
            && !ids.contains(&decl.id)
        {
            return false;
        }
        if let Some(slots) = &self.slots
            && !slots.contains(&decl.slot)
        {
            return false;
        }
        if let Some(tags) = &self.tags
            && !decl.tags.iter().any(|tag| tags.contains(tag))
        {
            return false;
        }
        true
    }
}

/// Whether `module` satisfies `rule`.
fn module_matches(module: &str, rule: &ModuleMatch) -> bool {
    match rule {
        ModuleMatch::Exact(name) => module == *name,
        ModuleMatch::Under(prefix) => {
            module == *prefix
                || module
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with("::"))
        }
    }
}

/// One installed declaration, copied out of its [`HookDecl`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InstalledHook {
    /// Stable identifier, the handler type name.
    pub id: &'static str,
    /// Grouping name, e.g. `"audit::smtp"`.
    pub module: &'static str,
    /// The slot it bound to.
    pub slot: Slot,
    /// PocketBase collection/custom tags.
    pub tags: &'static [&'static str],
    /// PocketBase `Handler.Priority`; lower runs first.
    pub priority: i32,
}

impl InstalledHook {
    /// Snapshots `decl`.
    #[must_use]
    pub fn of(decl: &HookDecl) -> Self {
        Self {
            id: decl.id,
            module: decl.module,
            slot: decl.slot,
            tags: decl.tags,
            priority: decl.priority,
        }
    }
}

/// What an install run actually bound.
#[derive(Clone, Debug, Default)]
pub struct InstallReport {
    /// What was installed, in declaration order.
    ///
    /// A snapshot rather than a borrow of the declaration: the design's
    /// diagnostic output (`DESIGN.md:404-410`) prints module, slot, tags and
    /// priority per row, which an id alone cannot render — and copying those
    /// `&'static` fields keeps a stack-allocated declaration usable, which
    /// borrowing the whole declaration would not.
    pub installed: Vec<InstalledHook>,
    /// Conflicts detected among the installed declarations.
    pub conflicts: Vec<Conflict>,
}

impl InstallReport {
    /// The installed ids alone, for callers that only need to count or match.
    #[must_use]
    pub fn installed_ids(&self) -> Vec<&'static str> {
        self.installed.iter().map(|decl| decl.id).collect()
    }

    /// Emits the design's install diagnostics through `tracing`.
    ///
    /// `DESIGN.md:401-412` promises that installation says what it bound and
    /// warns about interference, so a deployment can answer "which hooks are
    /// live" without reading the binary. Conflicts are warnings because
    /// PocketBase tolerates them; the order is merely undefined.
    pub fn log_diagnostics(&self) {
        if self.installed.is_empty() {
            tracing::info!("installed 0 hook(s)");
        } else {
            tracing::info!("installed {} hook(s):", self.installed.len());
            for line in self.diagnostic_lines() {
                tracing::info!("     {line}");
            }
        }
        for conflict in &self.conflicts {
            match &conflict.kind {
                ConflictKind::UndefinedOrder { a, b } => tracing::warn!(
                    "conflict on {}: `{a}` and `{b}` share tags and priority — order undefined",
                    conflict.slot.field()
                ),
                ConflictKind::CrossModule {
                    a,
                    b,
                    a_module,
                    b_module,
                } => tracing::warn!(
                    "conflict on {}: `{a_module}` ({a}) and `{b_module}` ({b}) both bind it",
                    conflict.slot.field()
                ),
            }
        }
    }

    /// One line per installed declaration, in the design's diagnostic shape.
    ///
    /// ```
    /// # // The exact rows depend on what was installed; the shape is:
    /// # // "audit::smtp   on_record_create_success  [posts]  prio 0   smtp_audit"
    /// ```
    #[must_use]
    pub fn diagnostic_lines(&self) -> Vec<String> {
        self.installed
            .iter()
            .map(|decl| {
                let tags = if decl.tags.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", decl.tags.join(","))
                };
                format!(
                    "{}   {} {} prio {}   {}",
                    decl.module,
                    decl.slot.field(),
                    tags,
                    decl.priority,
                    decl.id
                )
            })
            .collect()
    }
}

/// Two declarations that can interfere with one another.
#[derive(Clone, Debug)]
pub struct Conflict {
    /// The slot both bind to.
    pub slot: Slot,
    /// What kind of interference this is.
    pub kind: ConflictKind,
}

/// The interference between two declarations.
#[derive(Clone, Debug)]
pub enum ConflictKind {
    /// Same slot, same tags, same priority: the relative order is whatever the
    /// registration order happens to be.
    UndefinedOrder {
        /// First declaration id.
        a: &'static str,
        /// Second declaration id.
        b: &'static str,
    },
    /// Same slot and tags but different modules: two groups are touching one
    /// event, which usually means an implicit dependency.
    CrossModule {
        /// First declaration id.
        a: &'static str,
        /// Second declaration id.
        b: &'static str,
        /// First declaration module.
        a_module: &'static str,
        /// Second declaration module.
        b_module: &'static str,
    },
}

impl InstallReport {
    /// Whether anything was installed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.installed.is_empty()
    }
}

/// Installs every declaration that `selector` accepts.
///
/// Returns what was bound plus any conflicts, so a caller can log a startup
/// summary or assert in a test that exactly one handler was installed.
///
/// Declarations without an `install` (stateful handlers) are skipped here and
/// must be bound explicitly through their generated `*_with_instance`
/// function; they still take part in conflict detection, because the conflict
/// is a property of the declaration, not of how it was bound.
///
/// A declaration carrying `build` is skipped even when it also carries
/// `install`: `build` wins in both entry points (see the loop below), and this
/// one cannot host it, so the honest outcome is "not installed here" rather
/// than a binding that differs from [`install_with_app`]'s.
pub fn install(hooks: &mut AppHooks, decls: &[&HookDecl], selector: &Selector) -> InstallReport {
    let accepted = accepted_decls(decls, selector);
    let conflicts = detect_conflicts(&accepted);

    let mut installed = Vec::with_capacity(accepted.len());
    for decl in &accepted {
        // `build` wins over `install`, in this entry point too. A declaration
        // with both fields is hand-built (the macro makes them mutually
        // exclusive), and binding its `install` arm here while
        // [`install_with_app`] binds its `build` arm would make the same
        // declaration mean two different things depending on the entry point.
        // Since this path has no `&App`, the `build` arm is unreachable and the
        // only consistent answer is to skip the declaration entirely — the
        // same "invisible in this path" behaviour a `build`-only declaration
        // already has.
        if decl.build.is_some() {
            continue;
        }
        if let Some(install) = decl.install {
            install(hooks);
            installed.push(InstalledHook::of(decl));
        }
    }

    let report = InstallReport {
        installed,
        conflicts,
    };
    report.log_diagnostics();
    report
}

/// Installs declarations onto an app, including the `build =` ones.
///
/// This is the entry point that can do everything [`install`] can, plus the
/// configured handlers. The two are sequenced per declaration — read the app,
/// then write the registry — because `App` owns its registry behind an `Arc`
/// and the borrows must not overlap.
///
/// Callers that only hold `&mut AppHooks` keep using [`install`]; a
/// `build =` declaration is simply invisible to them, which is what keeps that
/// signature useful for tests.
///
/// Precedence: when a hand-built declaration somehow carries both fields,
/// `build` wins here — and [`install`] agrees by skipping such a declaration
/// outright, so the pair never binds two different implementations.
pub fn install_with_app(app: &mut App, decls: &[&HookDecl], selector: &Selector) -> InstallReport {
    let accepted = accepted_decls(decls, selector);
    let conflicts = detect_conflicts(&accepted);

    let mut installed = Vec::with_capacity(accepted.len());
    for decl in &accepted {
        if let Some(build) = decl.build {
            // Phase one reads `app`, phase two writes it. The borrow from
            // phase one ends before `hooks_mut` is reached.
            build.bind(app);
            installed.push(InstalledHook::of(decl));
        } else if let Some(install) = decl.install {
            install(app.hooks_mut());
            installed.push(InstalledHook::of(decl));
        }
    }

    let report = InstallReport {
        installed,
        conflicts,
    };
    report.log_diagnostics();
    report
}

/// The declarations `selector` accepts, in declaration order.
fn accepted_decls<'a>(decls: &[&'a HookDecl], selector: &Selector) -> Vec<&'a HookDecl> {
    decls
        .iter()
        .copied()
        .filter(|decl| selector.matches(decl))
        .collect()
}

/// Installing hook declarations directly on an [`App`].
///
/// `InstallCtx` is the right tool when hooks **and** routes install together,
/// because it needs the server builder too. Most callers only have an app —
/// a test, a plugin's `register`, an embedder wiring its own modules — and
/// forcing a `ServerBuilder` on them would be a false requirement.
///
/// This is an extension trait rather than inherent methods on `App` because
/// `App` lives in `ferrobase-core`, which does not depend on this crate, and
/// `HookDecl` lives here. The two cannot meet in the other direction without
/// inverting the dependency.
pub trait AppInstallExt {
    /// Installs every declaration `selector` accepts.
    ///
    /// Returns the report, so a caller can log the count or assert on
    /// conflicts.
    fn install_hooks(&mut self, decls: &[&HookDecl], selector: &Selector) -> InstallReport;

    /// Installs every declaration whose module is `name` exactly.
    fn install_hooks_module(&mut self, name: &'static str, decls: &[&HookDecl]) -> InstallReport;

    /// Installs every declaration under `prefix`, `::` descendants included.
    fn install_hooks_module_under(
        &mut self,
        prefix: &'static str,
        decls: &[&HookDecl],
    ) -> InstallReport;

    /// Installs **every** declaration in the binary, discovered through
    /// `inventory`.
    ///
    /// This is the application-layer entry point: `main` calls it once and
    /// every `#[hook]` in every linked crate is bound. Tests should prefer the
    /// explicit `install_hooks` form so one test cannot install another's
    /// handlers.
    ///
    /// # Not the same as `decl::install_all`
    ///
    /// [`crate::decl::install_all`] is the *older* free function: it takes
    /// `&mut AppHooks` and replays the `HookRegistration` inventory submitted by
    /// the deprecated `#[on_record_create]`-style attributes. This method
    /// collects `HookDecl` instead, so it sees `#[hook]` declarations. They are
    /// separate inventories and neither implies the other — a binary that mixes
    /// both styles must call both.
    ///
    /// Distinct from [`Self::install_hooks`] in *discovery*, not in
    /// *assembly*: both run the same `Selector` over the same declarations.
    fn install_all(&mut self) -> InstallReport;

    /// Installs every declared hook whose module is `name` exactly.
    fn install_module(&mut self, name: &'static str) -> InstallReport;

    /// Installs every declared hook under `prefix`, `::` descendants included.
    fn install_module_under(&mut self, prefix: &'static str) -> InstallReport;
}

/// Every declaration the linker collected.
fn collected_decls() -> Vec<&'static HookDecl> {
    inventory::iter::<HookDecl>().collect()
}

impl AppInstallExt for App {
    fn install_hooks(&mut self, decls: &[&HookDecl], selector: &Selector) -> InstallReport {
        install_with_app(self, decls, selector)
    }

    fn install_hooks_module(&mut self, name: &'static str, decls: &[&HookDecl]) -> InstallReport {
        self.install_hooks(decls, &Selector::module(name))
    }

    fn install_hooks_module_under(
        &mut self,
        prefix: &'static str,
        decls: &[&HookDecl],
    ) -> InstallReport {
        self.install_hooks(decls, &Selector::module_under(prefix))
    }

    fn install_all(&mut self) -> InstallReport {
        let decls = collected_decls();
        install_with_app(self, &decls, &Selector::all())
    }

    fn install_module(&mut self, name: &'static str) -> InstallReport {
        let decls = collected_decls();
        install_with_app(self, &decls, &Selector::module(name))
    }

    fn install_module_under(&mut self, prefix: &'static str) -> InstallReport {
        let decls = collected_decls();
        install_with_app(self, &decls, &Selector::module_under(prefix))
    }
}

/// The `&mut App` mirror, which exists so `(&mut app).install_all()` works
/// alongside `app.install_all()`.
///
/// Every method delegates to the `App` impl instead of repeating its body: the
/// two impls are one behaviour seen through two receiver types, and a verbatim
/// copy is exactly how they would drift apart. `self` here is
/// `&mut &mut App`, and `App::method(self, ...)` reborrows it to `&mut App`,
/// so the call lands on the `App` impl rather than recursing.
impl AppInstallExt for &mut App {
    fn install_hooks(&mut self, decls: &[&HookDecl], selector: &Selector) -> InstallReport {
        App::install_hooks(self, decls, selector)
    }

    fn install_hooks_module(&mut self, name: &'static str, decls: &[&HookDecl]) -> InstallReport {
        App::install_hooks_module(self, name, decls)
    }

    fn install_hooks_module_under(
        &mut self,
        prefix: &'static str,
        decls: &[&HookDecl],
    ) -> InstallReport {
        App::install_hooks_module_under(self, prefix, decls)
    }

    fn install_all(&mut self) -> InstallReport {
        App::install_all(self)
    }

    fn install_module(&mut self, name: &'static str) -> InstallReport {
        App::install_module(self, name)
    }

    fn install_module_under(&mut self, prefix: &'static str) -> InstallReport {
        App::install_module_under(self, prefix)
    }
}

/// Runs installations against one app, accumulating the reports.
///
/// Exists so a module can install hook declarations and route declarations
/// through one object, and so the caller gets a single aggregated report
/// instead of merging several by hand:
///
/// ```ignore
/// let mut ctx = InstallCtx::new(&mut app);
/// audit::install(&mut ctx, &Selector::all());
/// search::install(&mut ctx, &Selector::all());
/// let report = ctx.finish();
/// ```
pub struct InstallCtx<'a> {
    app: &'a mut App,
    report: InstallReport,
    routes: RouteReport,
}

impl<'a> InstallCtx<'a> {
    /// Wraps an app for installation.
    pub fn new(app: &'a mut App) -> Self {
        Self {
            app,
            report: InstallReport::default(),
            routes: RouteReport::default(),
        }
    }

    /// Installs route entries `selector` accepts onto `builder`.
    ///
    /// Hooks and routes are installed from the same object because a module
    /// ships both: its handlers and the routes that trigger them. They land on
    /// different targets — hooks on the app's registry, routes on the server
    /// builder — so the two reports stay separate rather than being flattened
    /// into one count that could not be acted on.
    pub fn install_routes(
        &mut self,
        builder: &mut crate::server::ServerBuilder,
        entries: Vec<crate::route_decl::RouteEntry>,
        selector: &Selector,
    ) -> usize {
        let report = crate::route_decl::install_routes(builder, entries, selector);
        let count = report.registered.len();
        self.routes.registered.extend(report.registered);
        self.routes.conflicts.extend(report.conflicts);
        count
    }

    /// Installs the routes of every entry whose module is `name` exactly.
    pub fn install_routes_module(
        &mut self,
        builder: &mut crate::server::ServerBuilder,
        name: &'static str,
        entries: Vec<crate::route_decl::RouteEntry>,
    ) -> usize {
        self.install_routes(builder, entries, &Selector::module(name))
    }

    /// The accumulated route report.
    #[must_use]
    pub fn finish_routes(self) -> (InstallReport, RouteReport) {
        (self.report, self.routes)
    }

    /// Installs every declaration `selector` accepts.
    ///
    /// Returns how many were bound, so a module can report its own count.
    ///
    /// This goes through [`install_with_app`], not the hooks-only [`install`]:
    /// the context holds the whole app, so a `build =` declaration is
    /// installable here, and skipping it made the design's own `build =` example
    /// unreachable through the one entry point that installs hooks and routes
    /// together. The `&mut *self.app` reborrow keeps the field usable for the
    /// report accumulation that follows.
    pub fn install(&mut self, decls: &[&HookDecl], selector: &Selector) -> usize {
        let report = install_with_app(&mut *self.app, decls, selector);
        let count = report.installed.len();
        self.report.installed.extend(report.installed);
        self.report.conflicts.extend(report.conflicts);
        count
    }

    /// Installs every declaration whose module is `name` exactly.
    pub fn install_module(&mut self, name: &'static str, decls: &[&HookDecl]) -> usize {
        self.install(decls, &Selector::module(name))
    }

    /// Installs every declaration under `prefix`, `::` descendants included.
    pub fn install_module_under(&mut self, prefix: &'static str, decls: &[&HookDecl]) -> usize {
        self.install(decls, &Selector::module_under(prefix))
    }

    /// The accumulated report.
    #[must_use]
    pub fn finish(self) -> InstallReport {
        self.report
    }

    /// The app being installed into, for declarations that inspect settings.
    #[must_use]
    pub fn app(&self) -> &App {
        self.app
    }
}

/// Finds declaration pairs that can interfere.
fn detect_conflicts(accepted: &[&HookDecl]) -> Vec<Conflict> {
    let mut conflicts = Vec::new();
    for (index, a) in accepted.iter().enumerate() {
        for b in &accepted[index + 1..] {
            if a.slot != b.slot || a.tags != b.tags {
                continue;
            }
            let kind = if a.priority == b.priority {
                ConflictKind::UndefinedOrder { a: a.id, b: b.id }
            } else if a.module != b.module {
                ConflictKind::CrossModule {
                    a: a.id,
                    b: b.id,
                    a_module: a.module,
                    b_module: b.module,
                }
            } else {
                continue;
            };
            conflicts.push(Conflict { slot: a.slot, kind });
        }
    }
    conflicts
}

#[cfg(test)]
mod selector_composition_tests {
    use super::{Selector, Slot};
    use crate::hook_registry::HookDecl;

    fn decl(module: &'static str, slot: Slot, tags: &'static [&'static str]) -> HookDecl {
        HookDecl {
            id: "H",
            module,
            slot,
            tags,
            priority: 0,
            install: None,
            build: None,
        }
    }

    #[test]
    fn and_requires_both_dimensions() {
        let selector = Selector::module("audit").and(Selector::tag("posts"));
        assert!(selector.matches(&decl("audit", Slot::RecordCreate, &["posts"])));
        // Right module, wrong tag.
        assert!(!selector.matches(&decl("audit", Slot::RecordCreate, &["docs"])));
        // Right tag, wrong module.
        assert!(!selector.matches(&decl("other", Slot::RecordCreate, &["posts"])));
    }

    #[test]
    fn and_keeps_an_open_dimension_open() {
        let selector = Selector::module("audit").and(Selector::all());
        assert!(selector.matches(&decl("audit", Slot::RecordCreate, &["x"])));
        assert!(!selector.matches(&decl("other", Slot::RecordCreate, &["x"])));
    }

    #[test]
    fn or_accepts_either_module() {
        let selector = Selector::module("audit").or(Selector::module("billing"));
        assert!(selector.matches(&decl("audit", Slot::RecordCreate, &[])));
        assert!(selector.matches(&decl("billing", Slot::RecordCreate, &[])));
        assert!(!selector.matches(&decl("other", Slot::RecordCreate, &[])));
    }

    #[test]
    fn or_across_dimensions_still_requires_both() {
        // `or` unions within a dimension. Across dimensions the model stays
        // "satisfy every constrained dimension", so this is an intersection:
        // there is no way to say "either a module or a tag" in one selector.
        let selector = Selector::module("audit").or(Selector::tag("posts"));
        assert!(selector.matches(&decl("audit", Slot::RecordCreate, &["posts"])));
        assert!(!selector.matches(&decl("audit", Slot::RecordCreate, &[])));
        assert!(!selector.matches(&decl("other", Slot::RecordCreate, &["posts"])));
    }

    #[test]
    fn and_and_or_agree_within_a_dimension() {
        // A selector is a conjunction over dimensions, and each dimension holds
        // alternatives. So `a.and(b)` and `a.or(b)` coincide by construction:
        // within a dimension either list matches, across dimensions every
        // constrained dimension must match. This test pins that down so the two
        // names cannot silently drift into different behaviour.
        let pair = [
            Selector::module("audit").and(Selector::module("billing")),
            Selector::module("audit").or(Selector::module("billing")),
        ];
        for selector in &pair {
            assert!(selector.matches(&decl("audit", Slot::RecordCreate, &[])));
            assert!(selector.matches(&decl("billing", Slot::RecordCreate, &[])));
            assert!(!selector.matches(&decl("ops", Slot::RecordCreate, &[])));
        }
    }

    #[test]
    fn or_against_all_stays_open() {
        let selector = Selector::module("audit").or(Selector::all());
        assert!(selector.matches(&decl("audit", Slot::RecordCreate, &[])));
        assert!(!selector.matches(&decl("other", Slot::RecordCreate, &[])));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decl(id: &'static str, module: &'static str, tags: &'static [&'static str]) -> HookDecl {
        HookDecl {
            id,
            module,
            slot: Slot::RecordCreateSuccess,
            tags,
            priority: 0,
            install: Some(|_| {}),
            build: None,
        }
    }

    /// The report must carry enough to render the design's install table
    /// (`DESIGN.md:404-410`), which prints module, slot, tags and priority —
    /// an id alone cannot do that.
    #[test]
    fn installed_hook_snapshots_every_diagnostic_field() {
        let declaration = HookDecl {
            id: "SmtpAudit",
            module: "audit::smtp",
            slot: Slot::RecordCreateSuccess,
            tags: &["posts"],
            priority: -10,
            install: Some(|_| {}),
            build: None,
        };
        let report = InstallReport {
            installed: vec![InstalledHook::of(&declaration)],
            conflicts: Vec::new(),
        };

        assert_eq!(report.installed_ids(), vec!["SmtpAudit"]);
        let installed = report.installed[0];
        assert_eq!(installed.module, "audit::smtp");
        assert_eq!(installed.slot, Slot::RecordCreateSuccess);
        assert_eq!(installed.tags, &["posts"]);
        assert_eq!(installed.priority, -10);

        // G1: the whole row, not `contains`. A `contains` guard accepted a
        // sample missing the space before `[tags]` and padding the module
        // column, so the sample could drift without any test noticing. The
        // string is copied from the implementation's real output.
        assert_eq!(
            report.diagnostic_lines()[0],
            "audit::smtp   on_record_create_success  [posts] prio -10   SmtpAudit",
            "three spaces after the module, one leading space inside `tags`, \
             three before the handler"
        );
    }

    /// G1: the remaining row shapes are byte-exact too — multiple tags are
    /// comma-separated with no space, and a positive priority carries no sign.
    ///
    /// The single-tag row lives in
    /// [`installed_hook_snapshots_every_diagnostic_field`]; this one covers the
    /// `[a,b]` join that no other test renders, so a `join(", ")` would turn
    /// it red.
    #[test]
    fn diagnostic_line_renders_multiple_tags_without_spaces() {
        let declaration = HookDecl {
            id: "Multi",
            module: "index",
            slot: Slot::RecordCreateSuccess,
            tags: &["docs", "posts"],
            priority: 3,
            install: Some(|_| {}),
            build: None,
        };
        let report = InstallReport {
            installed: vec![InstalledHook::of(&declaration)],
            conflicts: Vec::new(),
        };

        assert_eq!(
            report.diagnostic_lines()[0],
            "index   on_record_create_success  [docs,posts] prio 3   Multi"
        );
    }

    /// `install` only holds the registry, so a `build =` declaration is
    /// invisible to it — it needs `&App`. This pins the split rather than
    /// leaving callers to discover it when a handler silently never binds.
    #[test]
    fn install_without_an_app_skips_build_declarations() {
        struct NeverBuilds;
        impl ErasedBuild for NeverBuilds {
            fn bind(&self, _app: &mut App) {
                panic!("install(&mut AppHooks) must not reach a build declaration");
            }
        }
        static NEVER: NeverBuilds = NeverBuilds;

        let build_decl = HookDecl {
            id: "Configured",
            module: "m",
            slot: Slot::RecordCreateSuccess,
            tags: &[],
            priority: 0,
            install: None,
            build: Some(&NEVER),
        };
        let plain_decl = HookDecl {
            id: "Plain",
            module: "m",
            slot: Slot::RecordCreateSuccess,
            tags: &[],
            priority: 0,
            install: Some(|_| {}),
            build: None,
        };

        let mut hooks = AppHooks::default();
        let report = install(&mut hooks, &[&build_decl, &plain_decl], &Selector::all());

        assert_eq!(
            report.installed_ids(),
            vec!["Plain"],
            "only the stateless declaration is installable without an app"
        );
    }

    /// Tags are optional, and an untagged declaration must not render `[]`.
    ///
    /// G1: the whole row is asserted, so `[]` coming back is only one of the
    /// ways this can go red; a missing space before `prio` fails here too.
    #[test]
    fn diagnostic_line_omits_empty_tags() {
        let declaration = HookDecl {
            id: "Bare",
            module: "m",
            slot: Slot::RecordCreateSuccess,
            tags: &[],
            priority: 0,
            install: Some(|_| {}),
            build: None,
        };
        let report = InstallReport {
            installed: vec![InstalledHook::of(&declaration)],
            conflicts: Vec::new(),
        };
        assert_eq!(
            report.diagnostic_lines()[0],
            "m   on_record_create_success  prio 0   Bare",
            "empty tags render as an empty segment, leaving two spaces before `prio`"
        );
    }

    /// `none()` must be the identity of `or` and annihilate `and`.
    ///
    /// It used to be spelled as an empty `ids` set, which closed that dimension
    /// and made `none().or(x)` match nothing — the opposite of what its doc
    /// promised, and easy to hit when building a list of alternatives.
    #[test]
    fn none_is_the_identity_of_or_and_annihilates_and() {
        let decl = decl("a", "audit", &[]);
        let audit = Selector::module("audit");

        assert!(!Selector::none().matches(&decl), "`none` matches nothing");

        let widened = Selector::none().or(Selector::module("audit"));
        assert!(
            widened.matches(&decl),
            "`none().or(x)` must match what `x` matches"
        );

        let widened = Selector::module("audit").or(Selector::none());
        assert!(
            widened.matches(&decl),
            "`x.or(none())` must match what `x` matches"
        );

        let narrowed = Selector::none().and(audit);
        assert!(!narrowed.matches(&decl), "`none` annihilates `and`");

        // `or_module` is a widening too, so it must behave like `or`.
        let widened = Selector::none().or_module("audit");
        assert!(
            widened.matches(&decl),
            "`none().or_module(x)` must match what `module(x)` matches"
        );
    }

    #[test]
    fn module_exact_does_not_match_children() {
        let selector = Selector::module("audit");
        assert!(selector.matches(&decl("a", "audit", &[])));
        assert!(!selector.matches(&decl("b", "audit::smtp", &[])));
        assert!(!selector.matches(&decl("c", "auditx", &[])));
    }

    #[test]
    fn module_under_matches_descendants_but_respects_boundary() {
        let selector = Selector::module_under("audit");
        assert!(selector.matches(&decl("a", "audit", &[])));
        assert!(selector.matches(&decl("b", "audit::smtp", &[])));
        assert!(selector.matches(&decl("c", "audit::smtp::greylist", &[])));
        assert!(
            !selector.matches(&decl("d", "auditx", &[])),
            "auditx is not a child of audit"
        );
    }

    #[test]
    fn all_matches_everything_and_none_matches_nothing() {
        let any = decl("a", "m", &[]);
        assert!(Selector::all().matches(&any));
        assert!(!Selector::none().matches(&any));
    }

    #[test]
    fn dimensions_are_anded() {
        let selector = Selector {
            modules: Some(vec![ModuleMatch::Exact("audit")]),
            tags: Some(vec!["posts"]),
            ..Selector::default()
        };
        assert!(selector.matches(&decl("a", "audit", &["posts"])));
        assert!(!selector.matches(&decl("b", "audit", &["docs"])));
        assert!(!selector.matches(&decl("c", "other", &["posts"])));
    }

    #[test]
    fn every_slot_has_a_distinct_field() {
        let mut fields = std::collections::HashSet::new();
        for slot in Slot::ALL {
            assert!(fields.insert(slot.field()), "{slot:?} reuses a field name");
        }
        assert_eq!(fields.len(), Slot::ALL.len());
        assert_eq!(Slot::ALL.len(), 88, "AppHooks has 88 slots");
    }

    #[test]
    fn same_slot_tags_and_priority_is_undefined_order() {
        let a = decl("a", "m1", &["posts"]);
        let b = decl("b", "m2", &["posts"]);
        let conflicts = detect_conflicts(&[&a, &b]);
        assert_eq!(conflicts.len(), 1);
        assert!(matches!(
            conflicts[0].kind,
            ConflictKind::UndefinedOrder { .. }
        ));
    }

    #[test]
    fn different_priority_across_modules_is_cross_module() {
        let a = decl("a", "m1", &["posts"]);
        let mut b = decl("b", "m2", &["posts"]);
        b.priority = -1;
        let conflicts = detect_conflicts(&[&a, &b]);
        assert_eq!(conflicts.len(), 1);
        assert!(matches!(
            conflicts[0].kind,
            ConflictKind::CrossModule { .. }
        ));
    }

    #[test]
    fn different_tags_do_not_conflict() {
        let a = decl("a", "m1", &["posts"]);
        let b = decl("b", "m1", &["docs"]);
        assert!(detect_conflicts(&[&a, &b]).is_empty());
    }

    /// An app for the `build =` tests.
    ///
    /// `App::new` installs nothing and touches no files, so a throwaway config
    /// is enough; the tag keeps parallel tests off each other's data directory.
    fn test_app(tag: &str) -> App {
        let config = ferrobase_core::Config::new(
            std::env::temp_dir().join(format!(
                "ferrobase-hook-registry-{}-{tag}",
                std::process::id()
            )),
            "127.0.0.1:0".parse().expect("socket addr"),
            true,
        );
        App::new(config)
    }

    /// A declaration carrying `build` must never bind its `install` arm, on any
    /// entry point.
    ///
    /// The macro makes the two arms mutually exclusive, so this shape is only
    /// reachable through a hand-built [`HookDecl`] — which is exactly where the
    /// two entry points used to disagree: `install_with_app` preferred `build`
    /// while `install` preferred `install`, so one declaration bound two
    /// different implementations. `build` wins in both: here it binds on the
    /// app path and is skipped outright on the hooks-only path (no `&App`, so
    /// the winning arm is unreachable and binding the loser would be wrong).
    #[test]
    fn build_wins_over_install_on_the_app_entry_point() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static BUILT: AtomicUsize = AtomicUsize::new(0);
        static INSTALLED: AtomicUsize = AtomicUsize::new(0);

        struct CountingBuild;
        impl ErasedBuild for CountingBuild {
            fn bind(&self, _app: &mut App) {
                BUILT.fetch_add(1, Ordering::SeqCst);
            }
        }
        static BUILD: CountingBuild = CountingBuild;

        let both = HookDecl {
            id: "Both",
            module: "m",
            slot: Slot::RecordCreateSuccess,
            tags: &[],
            priority: 0,
            install: Some(|_| {
                INSTALLED.fetch_add(1, Ordering::SeqCst);
            }),
            build: Some(&BUILD),
        };

        let mut app = test_app("app-entry-point");
        let report = install_with_app(&mut app, &[&both], &Selector::all());

        assert_eq!(report.installed_ids(), vec!["Both"]);
        assert_eq!(
            BUILT.load(Ordering::SeqCst),
            1,
            "`build` is the winning arm"
        );
        assert_eq!(
            INSTALLED.load(Ordering::SeqCst),
            0,
            "the losing `install` arm must not run as well"
        );
    }

    #[test]
    fn build_wins_over_install_on_the_hooks_only_entry_point() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static BUILT: AtomicUsize = AtomicUsize::new(0);
        static INSTALLED: AtomicUsize = AtomicUsize::new(0);

        struct CountingBuild;
        impl ErasedBuild for CountingBuild {
            fn bind(&self, _app: &mut App) {
                BUILT.fetch_add(1, Ordering::SeqCst);
            }
        }
        static BUILD: CountingBuild = CountingBuild;

        let both = HookDecl {
            id: "Both",
            module: "m",
            slot: Slot::RecordCreateSuccess,
            tags: &[],
            priority: 0,
            install: Some(|_| {
                INSTALLED.fetch_add(1, Ordering::SeqCst);
            }),
            build: Some(&BUILD),
        };

        let mut hooks = AppHooks::default();
        let report = install(&mut hooks, &[&both], &Selector::all());

        // Exactly nothing binds here, and that is the point. `build` wins, so
        // the `install` arm is not the fallback — without an app the winning
        // arm is unreachable, and this entry point says so instead of silently
        // binding the other implementation.
        assert!(
            report.installed.is_empty(),
            "`build` wins, and the hooks-only path cannot host it: {:?}",
            report.installed_ids()
        );
        assert_eq!(
            INSTALLED.load(Ordering::SeqCst),
            0,
            "`install` must not run"
        );
        assert_eq!(
            BUILT.load(Ordering::SeqCst),
            0,
            "there is no app to build from"
        );
        assert!(hooks.on_record_create_success.is_empty());
    }

    /// `InstallCtx` owns an `&mut App`, so it must install a `build =`
    /// declaration.
    ///
    /// Pointing it back at the hooks-only [`install`] makes this red: the
    /// declaration silently disappears from the report and never binds, which
    /// is the defect the design's own `build =` example hit.
    #[test]
    fn install_ctx_installs_build_declarations() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static BUILT: AtomicUsize = AtomicUsize::new(0);

        struct CountingBuild;
        impl ErasedBuild for CountingBuild {
            fn bind(&self, _app: &mut App) {
                BUILT.fetch_add(1, Ordering::SeqCst);
            }
        }
        static BUILD: CountingBuild = CountingBuild;

        let configured = HookDecl {
            id: "Configured",
            module: "m",
            slot: Slot::RecordCreateSuccess,
            tags: &[],
            priority: 0,
            install: None,
            build: Some(&BUILD),
        };

        let mut app = test_app("install-ctx-build");
        let mut ctx = InstallCtx::new(&mut app);
        assert_eq!(
            ctx.install(&[&configured], &Selector::all()),
            1,
            "the ctx has the app, so the `build` arm is reachable"
        );
        assert_eq!(ctx.finish().installed_ids(), vec!["Configured"]);
        assert_eq!(BUILT.load(Ordering::SeqCst), 1);
    }

    /// Shared sink for the diagnostic guards' `tracing` subscriber.
    ///
    /// The same shape as `tests/design_surface.rs`'s `CapturedOutput`, declared
    /// here again because a unit test cannot import from an integration test.
    #[derive(Clone, Default)]
    struct CapturedLog(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLog {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("captured log").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl CapturedLog {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().expect("captured log").clone())
                .expect("tracing rendered UTF-8")
        }
    }

    /// Runs `f` against a **thread-local** subscriber and returns what it
    /// logged, one `<LEVEL> <message>` line per event.
    ///
    /// `with_default`, never `set_global_default`: this binary runs its tests
    /// in parallel, and a global subscriber would swallow or duplicate their
    /// records. Time and target are the parts that vary per run, so they are
    /// dropped; the level stays because it is what separates the INFO install
    /// summary from the WARN conflict lines the doc promises.
    /// Drops the `INFO `/`WARN ` prefix the subscriber prepends to each event.
    ///
    /// The message text is the contract; the level rendering belongs to whatever
    /// subscriber the binary installs.
    fn strip_level_prefix(output: &str) -> String {
        output
            .lines()
            .map(|line| {
                // The subscriber indents the level, so trim before splitting.
                let trimmed = line.trim_start();
                match trimmed.split_once(' ') {
                    Some(("INFO" | "WARN", rest)) => rest.to_owned(),
                    _ => line.to_owned(),
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + if output.ends_with('\n') { "\n" } else { "" }
    }

    fn capture_logs<T>(f: impl FnOnce() -> T) -> (T, String) {
        let sink = CapturedLog::default();
        let writer = sink.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .without_time()
            .with_target(false)
            .with_max_level(tracing::Level::TRACE)
            .finish();
        let value = tracing::subscriber::with_default(subscriber, f);
        (value, sink.text())
    }

    /// G2: the install summary and the row under it are logged verbatim.
    ///
    /// Nothing in the repo called `log_diagnostics()` before this test, so its
    /// wording had no guard at all. The row is indented by the five spaces the
    /// `tracing::info!("     {line}")` call adds — not by padding inside
    /// `diagnostic_lines`, which is G1's business.
    #[test]
    fn log_diagnostics_announces_installed_hooks() {
        let declaration = HookDecl {
            id: "SmtpAudit",
            module: "audit::smtp",
            slot: Slot::RecordCreateSuccess,
            tags: &["posts"],
            priority: -10,
            install: Some(|_| {}),
            build: None,
        };
        let mut hooks = AppHooks::default();
        let (report, output) =
            capture_logs(|| install(&mut hooks, &[&declaration], &Selector::all()));

        assert_eq!(report.installed_ids(), vec!["SmtpAudit"]);
        // The `INFO` prefix is the subscriber's, not the message's (see
        // `docs/hooks/parts/05-assembly-and-report.md`), so strip it before
        // comparing: asserting the harness's formatting would break on a
        // `tracing-subscriber` upgrade without anything being wrong.
        assert_eq!(
            strip_level_prefix(&output),
            concat!(
                "installed 1 hook(s):\n",
                "     audit::smtp   on_record_create_success  [posts] prio -10   SmtpAudit\n",
            )
        );
    }

    /// G2: an empty report logs exactly one line — `installed 0 hook(s)`, with
    /// no header and no rows.
    #[test]
    fn log_diagnostics_announces_an_empty_install() {
        let mut hooks = AppHooks::default();
        let (report, output) = capture_logs(|| install(&mut hooks, &[], &Selector::all()));

        assert!(report.is_empty());
        assert_eq!(strip_level_prefix(&output), "installed 0 hook(s)\n");
    }

    /// G2: both conflict kinds are WARN lines, one per conflict, after the
    /// install summary.
    ///
    /// `a` and `b` conflict because they share tags *and* priority
    /// (`UndefinedOrder`); `a` and `d` share tags but differ in both priority
    /// and module (`CrossModule`). `b` and `d` share a module, so that pair is
    /// deliberately not a conflict — it keeps the assertion down to one line
    /// per kind.
    #[test]
    fn log_diagnostics_warns_about_both_conflict_kinds() {
        let a = decl("a", "m1", &["posts"]);
        let b = decl("b", "m2", &["posts"]);
        let mut d = decl("d", "m2", &["posts"]);
        d.priority = -1;

        let mut hooks = AppHooks::default();
        let (report, output) =
            capture_logs(|| install(&mut hooks, &[&a, &b, &d], &Selector::all()));

        assert_eq!(report.installed_ids(), vec!["a", "b", "d"]);
        assert_eq!(report.conflicts.len(), 2);
        assert_eq!(
            strip_level_prefix(&output),
            concat!(
                "installed 3 hook(s):\n",
                "     m1   on_record_create_success  [posts] prio 0   a\n",
                "     m2   on_record_create_success  [posts] prio 0   b\n",
                "     m2   on_record_create_success  [posts] prio -1   d\n",
                "conflict on on_record_create_success: `a` and `b` share tags and priority — order undefined\n",
                "conflict on on_record_create_success: `m1` (a) and `m2` (d) both bind it\n",
            )
        );
    }

    /// G6: the doc promises a skipped `build` declaration produces no log line.
    ///
    /// Skipping is only acceptable because it is silent and documented; a
    /// "skipping <id>" line would make the doc wrong, and this test turns that
    /// into a red run instead of a slow drift. The whole output is asserted,
    /// not just the id's absence: a line that names no id would still
    /// contradict the doc's "静默".
    #[test]
    fn skipping_a_build_declaration_is_silent() {
        struct NeverBuilds;
        impl ErasedBuild for NeverBuilds {
            fn bind(&self, _app: &mut App) {
                panic!("the hooks-only entry point must not reach a build declaration");
            }
        }
        static NEVER: NeverBuilds = NeverBuilds;

        let skipped = HookDecl {
            id: "Configured",
            module: "m",
            slot: Slot::RecordCreateSuccess,
            tags: &[],
            priority: 0,
            install: None,
            build: Some(&NEVER),
        };

        let mut hooks = AppHooks::default();
        let (report, output) = capture_logs(|| install(&mut hooks, &[&skipped], &Selector::all()));

        assert!(
            report.is_empty(),
            "the build declaration is not installable here"
        );
        assert!(
            !output.contains("Configured"),
            "a skipped declaration must not be mentioned:\n{output}"
        );
        // The only line is the empty-install summary: the skip added nothing.
        assert_eq!(strip_level_prefix(&output), "installed 0 hook(s)\n");
    }
}
