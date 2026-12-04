## 测试形态

三个入口，按「要测什么」选：

| 入口 | 给出什么 | 用在哪 |
|---|---|---|
| `TestApp::new()` | 一个 bootstrap 好的 `TestApp`；`app.app()` 是 `&App` | 只关心 app / 注册表 / 直接跑 handler |
| `Fixture::new()` | `FixtureResult<Fixture>`（**包装器，不是 `App`**），能声明集合、注册用户、起真实 HTTP server | 端到端场景 |
| `boot_with_app(setup)` | `async fn`，返回 `TestApp`；`setup` 拿 `&mut App`，在 bootstrap 前跑 | 语料场景（`examples/pb-corpus/src/lib.rs:70`；`#[cfg(test)]` 的 `pub async fn`，只在 `cargo test -p pb-corpus` 下存在） |

`Fixture` 的取值路径：`.app()` → `&TestApp`，`.run()` → `FixtureResult<FixtureContext>`（`post_json` /
`get` / `post_json_authorized` 等 HTTP 辅助都在 `FixtureContext` 上）。`.fixture()` / `.into_parts()`
在 `user()` / `superuser()` 返回的 `FixtureUser` / `FixtureSuperuser` 上：前者给回
`&Fixture`，后者拆成 `(Fixture, SeededUser)` / `(Fixture, String)`。所以 `Fixture` 上既
没有 `install_module` 也没有 `record_event`。

还有一个必须知道的默认：`TestApp::builder().build()` 与 `Fixture::new()` 都会先绑
`RecordingHooks`（`on_bootstrap` / `on_terminate` 与 9 个 record 槽）。所以「测试里 hooks
是空的」不成立——除了这些 recorder，才是空的。要断言装了什么用 `InstallReport`
（`report.installed_ids()`），不要用「整张表为空」当断言。

前三个形态是可运行程序，`cargo test --doc` 会真正编译并运行它们；落到测试文件时，把入口
换成 `#[tokio::test]` / `#[test]`。④⑤ 的宿主是别的测试 crate，见各自说明。

### ① 直接调 handler —— 不碰注册表

```rust
use std::sync::Arc;

use ferrobase_core::Error;
use ferrobase_core::events::{RecordAction, RecordEvent};
use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_record::Record;
use ferrobase_schema::Collection;

struct AuditSink {
    sink: tokio::sync::mpsc::UnboundedSender<String>,
}

impl Hook<RecordEvent> for AuditSink {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        self.sink.send(ctx.event().record.id().to_owned()).ok();
        ctx.next().await
    }
}

#[tokio::main]
async fn main() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let hook = AuditSink { sink: tx };

    let collection = Arc::new(Collection::new_base("posts"));
    let record = Record::with_id(Arc::clone(&collection), "r1");
    let mut event = RecordEvent::new(record, None, Default::default(), RecordAction::Create);

    // 这条 handler 只用事件，不读 app；要 app 就另行 Ctx::with_app(..) 给一个。
    let mut ctx = Ctx::new(&mut event);
    hook.call(&mut ctx).await.expect("handler runs");

    assert_eq!(rx.recv().await.as_deref(), Some("r1"));
}
```

### ② 按模块装配 —— 整组一起装（显式 decl）

```rust
use std::net::SocketAddr;

use ferrobase_api::hook_registry::{AppInstallExt, ConflictKind, Selector};
use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{App, Config};

#[derive(Default)]
struct AuditHook;

#[ferrobase_hook_derive::hook(module = "audit", RecordCreateSuccess, default)]
impl Hook<RecordEvent> for AuditHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        ctx.next().await
    }
}

#[derive(Default)]
struct SmtpAudit;

#[ferrobase_hook_derive::hook(module = "audit::smtp", RecordCreateSuccess, default)]
impl Hook<RecordEvent> for SmtpAudit {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        ctx.next().await
    }
}

let mut app = App::new(Config::new(
    std::env::temp_dir().join("ferrobase-design-audit"),
    SocketAddr::from(([127, 0, 0, 1], 0)),
    true,
));

let decls = [&AUDIT_HOOK_RECORD_CREATE_SUCCESS_DECL, &SMTP_AUDIT_RECORD_CREATE_SUCCESS_DECL];
let report = app.install_hooks(&decls, &Selector::module_under("audit"));

assert_eq!(report.installed_ids(), vec!["AuditHook", "SmtpAudit"]);
// 同槽位、同 tags、同优先级 → 顺序未定义；这是报告里的一条 conflict，不是「没装上」。
assert_eq!(report.conflicts.len(), 1);
assert!(matches!(
    report.conflicts[0].kind,
    ConflictKind::UndefinedOrder { .. }
));
```

`App::new` 之后不 bootstrap 也能装配：装配只动注册表。

### ③ 只装一个 —— 精确到 id

```rust
# use std::net::SocketAddr;
#
# use ferrobase_api::hook_registry::{AppInstallExt, Selector};
# use ferrobase_core::events::RecordEvent;
# use ferrobase_core::hook_ctx::{Ctx, Hook};
# use ferrobase_core::{App, Config, Error};
#
# #[derive(Default)]
# struct AuditHook;
#
# #[ferrobase_hook_derive::hook(module = "audit", RecordCreateSuccess, default)]
# impl Hook<RecordEvent> for AuditHook {
#     async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
#         ctx.next().await
#     }
# }
#
# let mut app = App::new(Config::new(
#     std::env::temp_dir().join("ferrobase-design-select-id"),
#     SocketAddr::from(([127, 0, 0, 1], 0)),
#     true,
# ));
# let decls = [&AUDIT_HOOK_RECORD_CREATE_SUCCESS_DECL];
let report = app.install_hooks(&decls, &Selector::id("AuditHook"));
assert_eq!(report.installed_ids(), vec!["AuditHook"]);
```

`id` 是 handler 的**类型名**（`stringify!(Type)`），不是小写标识符；堆叠声明共用同一个
`id`，所以按 id 选中堆叠 handler 会一起选中它的所有槽位。

### ④ 端到端 —— 走真实 HTTP

```text
use ferrobase_api::hook_registry::AppInstallExt;
use ferrobase_testkit::{Fixture, TestApp};

#[tokio::test]
async fn slugify_end_to_end() {
    // 要装 hook 就得先拿到 &mut App：用 builder 的 app_setup，bootstrap 前装配。
    let app = TestApp::builder()
        .expect("create the temporary directory")
        .with_app_setup(|app| {
            app.install_module("posts");
        })
        .build()
        .await
        .expect("bootstrap");

    // Fixture 只是包装 TestApp，不复制它的 API。
    let fixture = Fixture::from_app(app).collection("posts", |fields| {
        fields.text("title").required().text("slug");
    });

    let context = fixture.run().await.expect("start the server");
    let reply = context
        .post_json(
            "/api/collections/posts/records",
            serde_json::json!({ "title": "My Post" }),
        )
        .await;

    reply.assert_ok();
    assert_eq!(reply.json()["slug"], "my-post");
    context.shutdown().await;
}
```

这段的宿主是 `ferrobase-testkit` 的测试：testkit 依赖本 crate（`ferrobase_testkit` →
`ferrobase-api`），本 crate 的 doctest 链接不到它，所以围栏是 `text`（改成 `no_run` 同样
过不了编译）。守卫测试是
`crates/ferrobase-testkit/tests/fixture.rs::install_module_then_end_to_end_via_the_fixture`
（`with_app_setup` 里按模块装 `posts`，再经真实 HTTP create 断言 `slug`）。不需要装 hook 的
端到端场景可以直接 `Fixture::new()...run()`，少一层 `TestApp`。

### ⑤ 语料场景 —— `boot_with_app`

```text
use ferrobase_api::hook_registry::{AppInstallExt, Selector};

#[tokio::test]
async fn bonus_grant_recomputes_the_owner_total() {
    // examples/pb-corpus/src/lib.rs:70 的 helper：#[cfg(test)] + dev-dependency
    // ferrobase-testkit；setup 拿 &mut App，bootstrap 之前跑，返回值是 TestApp。
    let app = pb_corpus::boot_with_app(move |app| {
        app.install_hooks(
            &[
                &BONUS_GRANT_HOOK_RECORD_CREATE_SUCCESS_DECL,
                &BONUS_GRANT_HOOK_RECORD_UPDATE_SUCCESS_DECL,
                &BONUS_GRANT_HOOK_RECORD_DELETE_SUCCESS_DECL,
            ],
            &Selector::module("bonus_grants"),
        );
    })
    .await;

    // app: TestApp；语料里的 post_json(&app, path, body) 等辅助直接可用。
    let _ = app;
}
```

`pb_corpus` 是 `examples/pb-corpus` 的测试列（`#[cfg(test)]`，testkit 只是它的
dev-dependency），`ferrobase-api` 的 doctest 链接不到它，所以这段围栏是 `text`；等价形状就是
`TestApp::builder().with_app_setup(setup).build()`。守卫测试是
`examples/pb-corpus/src/scenarios/record_hooks/rec-014.rs::rec_014_boot_with_app_installs_the_declaration_and_the_handler_runs`
（`boot_with_app` 的 setup 里按模块装 `bonus_grants`，再经真实 HTTP create 断言 handler 回填的值）。

**约定**：声明式装配一律显式（或按模块，或按 tag），因为语料一个二进制跑几百个场景；发现式的
`AppInstallExt::install_all()` 只属于应用层的 `main`。legacy 的
`ferrobase_api::decl::install_all` 是另一套 inventory（`#[on_record_create]` 系），语料里只有
`decl-001` 显式调用它。