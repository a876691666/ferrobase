## 用户态：五种写法

### ① 无状态

```rust
use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

fn slugify(title: &str) -> String {
    title.to_lowercase().replace(' ', "-")
}

#[derive(Default)]
struct Slugify;

#[ferrobase_hook_derive::hook(module = "posts", RecordCreateSuccess, tags = ["posts"], default)]
impl Hook<RecordEvent> for Slugify {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let title = ctx.event().record.get_str("title");
        ctx.event_mut().record.set("slug", slugify(&title));
        ctx.next().await
    }
}
```

`default` 是「这个 handler 可以用 `Default::default()` 造出来」的声明：它把声明的
`install` 字段填成 `Some(..)`，装配时据此绑定。但「只有带 `default` 才会被 `Selector`
装配」不成立——`build = ...`（从 app 造实例，与 `default` 互斥）也走同一条装配路径：
`install_with_app` 两者都认，只有只拿注册表的自由函数 `install(&mut AppHooks, ...)`
会跳过 `build`。两者都不带的声明照样能编译，但 `install` 是 `None`，装配路径直接跳过，
只能走下面 ③ 的 `*_with_instance` 入口。

### ② 基建参数（从 ctx 取）

```rust
use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

#[derive(Default)]
struct AuditHook;

#[ferrobase_hook_derive::hook(module = "audit", RecordCreateSuccess, tags = ["posts"], default)]
impl Hook<RecordEvent> for AuditHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let id = ctx.event().record.id().to_owned();

        // 日志自动带 module / slot / handler 三个结构化字段，不用自己拼。
        ctx.logger().info(format!("created {id}"));

        // ctx.db() 给的是 &Database：SQL 在 with_write 的闭包里跑。
        let row_id = id.clone();
        ctx.db()?
            .with_write(move |conn| {
                conn.execute(
                    "INSERT INTO `auditlog` (`id`) VALUES (?1)",
                    [row_id.as_str()],
                )
                .map(|_| ())
            })
            .await?;

        ctx.next().await
    }
}
```

### ③ 业务状态：channel（推荐给测试）

```rust
use tokio::sync::mpsc::UnboundedSender;

use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

struct AuditSink {
    sink: UnboundedSender<String>,
}

#[ferrobase_hook_derive::hook(module = "audit", RecordCreateSuccess, tags = ["posts"])]
impl Hook<RecordEvent> for AuditSink {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        self.sink.send(ctx.event().record.id().to_owned()).ok();
        ctx.next().await
    }
}

/// 本例的有状态 handler 不带 `default`：`Default` 造不出调用方那份 `sink`，
/// 只能用宏生成的 `*_with_instance` 入口绑定。
fn bind_audit_sink(hooks: &mut ferrobase_core::AppHooks, sink: UnboundedSender<String>) {
    audit_sink_with_instance_record_create_success(hooks, AuditSink { sink });
}
```

生成的入口名是 `<类型 snake>_with_instance_<槽位 snake>`；声明常量是
`<类型 SHOUTY>_<槽位 SHOUTY>_DECL`。

### ④ 业务状态：Mutex（需要读后改）

```rust
use std::sync::Mutex;

use serde_json::json;

use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

struct Window {
    hits: u32,
}

impl Window {
    fn exceeded(&self) -> bool {
        self.hits >= 60
    }
    fn bump(&mut self) {
        self.hits += 1;
    }
}

struct RateLimit {
    state: Mutex<Window>,
}

#[ferrobase_hook_derive::hook(module = "ratelimit", RecordCreateRequest, tags = ["posts"])]
impl Hook<ferrobase_core::events::RecordRequestEvent> for RateLimit {
    async fn call(
        &self,
        ctx: &mut Ctx<'_, ferrobase_core::events::RecordRequestEvent>,
    ) -> Result<(), Error> {
        // `Hook::call` 的 future 必须是 Send，而 `std::sync::MutexGuard` 不是 Send：
        // 拿锁后的读改写放进块作用域，在 `ctx.next().await` 之前释放。
        {
            let mut window = self.state.lock().unwrap();
            if window.exceeded() {
                return Err(Error::api(429, "Too many requests.", json!({})));
            }
            window.bump();
        }

        ctx.next().await
    }
}
```

`RecordCreateRequest` 这类**记录**请求槽（create / update / delete / list / view 五个）的
事件类型是 `RecordRequestEvent`，不是 `RecordEvent`；auth 类请求槽则各有自己的
`*RequestEvent`（如 `RecordAuthRequestEvent`）。写错类型是宏之外的第一道编译错误，
照抄时注意槽位与事件类型的对应。

锁也一样是编译错误：`std::sync::Mutex` 的 guard 不实现 `Send`，跨 `ctx.next().await`
持有会让 `Hook::call` 的 future 不满足 `Send` 约束（报错是 “future cannot be sent
between threads safely”）。所以要读后改就用块作用域把 guard 圈起来，而不是把锁带过 await。

### ⑤ 组合：状态 + 基建

```rust
use tokio::sync::mpsc::UnboundedSender;

use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

struct Notify {
    id: String,
    app_url: String,
}

struct NotifyHook {
    sink: UnboundedSender<Notify>,
}

#[ferrobase_hook_derive::hook(module = "notify", RecordUpdateSuccess, tags = ["posts"])]
impl Hook<RecordEvent> for NotifyHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        // settings 是 Arc<Settings> 快照，跨 await 持有无成本。
        let settings = ctx.settings()?;
        let id = ctx.event().record.id().to_owned();

        let send = self.sink.send(Notify {
            id,
            app_url: settings.meta.app_url.clone(),
        });
        if send.is_err() {
            // 失败不打断链：记 WARN 后继续。
            ctx.logger().warn("notify channel closed");
        }

        ctx.next().await
    }
}
```
