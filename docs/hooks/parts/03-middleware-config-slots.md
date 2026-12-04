## 环绕型中间件

`Middleware<E>` 这个 trait 是真的（见「核心类型」），但**没有槽位声明它**：`Slot` 的 88 项
里没有 route/middleware 一类，`#[hook]` 生成的 binder 也只调 `Hook::call`。HTTP 请求的
环绕声明入口是 `#[middleware]`，作用于一个自由的 `async fn`，参数是 `RouteEvent`：

```rust
use ferrobase_api::server::{MiddlewareResponse, RouteEvent};

/// 每个请求都跑；`event.next().await` 拿到下游（含路由 handler）的响应。
#[ferrobase_hook_derive::middleware(module = "metrics")]
async fn timing(event: RouteEvent) -> MiddlewareResponse {
    let started = std::time::Instant::now();
    // `next` 消费 `RouteEvent`（只能调一次），所以先取要用的东西再往下走。
    let path = event.request().uri().path().to_owned();

    let response = event.next().await;

    tracing::info!(
        path = %path,
        status = response.status().as_u16(),
        elapsed = ?started.elapsed(),
        "request"
    );
    response
}
```

签名差异要留意：`RouteEvent::next(self)` 拿走整个事件、返回 future（不是 `&mut` 上的方法），
所以天然只能调一次——第二次调用在编译期就是 use-after-move；`Ctx::next` 反过来是
`&mut self`，可以重复调用，第二次起是文档化的 no-op。

装配走同一个 `Selector`。`#[middleware]` 按函数名生成 `<FUNCTION>_MIDDLEWARE` 声明常量
（这里是 `TIMING_MIDDLEWARE`），`install_middlewares` 收一串 `&MiddlewareDecl`：

```rust
use std::net::SocketAddr;
use std::sync::Arc;

use ferrobase_api::hook_registry::Selector;
use ferrobase_api::middleware_decl::install_middlewares;
use ferrobase_api::server::{MiddlewareResponse, RouteEvent, ServerBuilder};
use ferrobase_core::{App, Config};

// 与上例同一个函数：声明常量由属性宏生成，本块重复一遍以自成一个程序。
#[ferrobase_hook_derive::middleware(module = "metrics")]
async fn timing(event: RouteEvent) -> MiddlewareResponse {
    event.next().await
}

let app = Arc::new(App::new(Config::new(
    std::env::temp_dir().join("ferrobase-design-middleware"),
    SocketAddr::from(([127, 0, 0, 1], 0)),
    true,
)));
let mut builder = ServerBuilder::new(app);

let report = install_middlewares(
    builder.route_table(),
    &[&TIMING_MIDDLEWARE],
    &Selector::module("metrics"),
);
assert_eq!(report.registered, vec!["timing"]);
```

`MiddlewareReport::registered` 列出这次真正装上的名字。

## 配置从 app 构造

```rust
use ferrobase_core::App;
use ferrobase_core::Error;
use ferrobase_core::events::RecordRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

struct RejectHook {
    message: String,
    enabled: bool,
}

impl RejectHook {
    fn from_app(app: &App) -> Self {
        let settings = app.settings();
        Self {
            message: settings.meta.app_name.clone(),
            enabled: settings.smtp.enabled,
        }
    }
}

#[ferrobase_hook_derive::hook(
    module = "guard",
    RecordCreateRequest,
    tags = ["posts"],
    build = Self::from_app
)]
impl Hook<RecordRequestEvent> for RejectHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordRequestEvent>) -> Result<(), Error> {
        if !self.enabled {
            return Ok(());
        }
        Err(Error::api(403, self.message.as_str(), serde_json::json!({})))
    }
}
```

`build = path` 里的 `path` 是「`&App` → 该类型实例」的函数；写 `Self::from_app` 时宏会把
`Self` 改写成真实类型（生成代码里的 `Self` 另有所指）。

**两条约束：**

1. `build` 与 `default` **互斥**，同时写宏直接报错。
2. `build` 的声明需要 `&mut App` 才能装配，所以凡是有 `&mut App` 的入口都能装它：
   `install_with_app`、`AppInstallExt` 的六个方法、以及 `InstallCtx::install`
   （它内部就走 `install_with_app`）。**唯一看不到 `build` 的是自由函数
   `install(&mut AppHooks, ...)`**——它拿不到 `App`，会静默跳过这类声明。

## 一个 handler 挂多个槽

```rust
use ferrobase_core::{App, Error};
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

async fn recompute_bonus(app: &App, user: &str) -> Result<(), Error> {
    app.execute(
        "UPDATE `users`
            SET `bonus_instances` = (
                SELECT COALESCE(SUM(`amount`), 0) FROM `bonus_grants` WHERE `user` = ?1
            )
          WHERE `id` = ?1",
        [user],
    )
    .await?;
    Ok(())
}

#[derive(Default)]
struct BonusChanged;

#[ferrobase_hook_derive::hook(module = "bonus", RecordCreateSuccess, tags = ["bonus_grants"], default)]
#[ferrobase_hook_derive::hook(module = "bonus", RecordUpdateSuccess, tags = ["bonus_grants"], default)]
#[ferrobase_hook_derive::hook(module = "bonus", RecordDeleteSuccess, tags = ["bonus_grants"], default)]
impl Hook<RecordEvent> for BonusChanged {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let user = ctx.event().record.get_str("user");
        let previous = ctx.event().original_str("user").unwrap_or_default();

        let app = ctx.app()?;
        recompute_bonus(&app, &user).await?;
        if !previous.is_empty() && previous != user {
            recompute_bonus(&app, &previous).await?;
        }
        ctx.next().await
    }
}
```

**堆叠成立的前提：一个 `impl` 块只实现一个 trait 实例**，所以几个堆叠的槽位共用同一个
事件类型（这里是 `RecordEvent`）。事件类型不同就得另开一个 `impl` 块——同一个类型分别
实现 `Hook<RecordEvent>` 与 `Hook<MailerEvent>` 是允许的（两个 `impl` 是不同 trait 实例，
互不重叠、不触发 `E0119`），只是不能塞进同一个 `impl` 块。

堆叠的副产物：每个属性生成一个 `<TYPE>_<SLOT>_DECL`，但 `id` 相同——`id` 是
**handler 名**，不是声明键，所以 `Selector::id("BonusChanged")` 会同时选中三个槽位。
