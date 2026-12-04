## 与现有 API 的关系

| 现有 | 新方案 |
|---|---|
| `bind` / `bind_tagged` | 保留（底层） |
| `tagged().bind()` | 保留（底层） |
| `hook!` 宏 | 保留；语料已零使用，见下节 |
| `#[on_record_create]` 等 6 个 | 保留（legacy 路径），新代码用 `#[hook(module = "...", Slot)]`，覆盖 88 槽 |
| `EventKind`（legacy 视图） | 扩到 88 变体，`EventKind::ALL` 与 `Slot::ALL` 同序同长 |

**新方案是增量，不删除已有路径。**

**本文的覆盖面**：上面几节讲的是声明式层（`#[hook]` / `Ctx` / `HookDecl` / `Selector` /
装配入口 / `InstallCtx`）。"底层"那一行指的是 `ferrobase_core::async_hooks` 的运行时注册表——
`AsyncHook` / `Handler` / `AsyncHandler` / `TaggedView`，以及 `bind` / `bind_tagged` /
`with_priority` / `unbind` / `clear` / `handlers`。它们照旧可用，但**本文不展开**：声明式层
不需要它们，而它们的契约写在各自类型的 rustdoc 里。legacy 路径同理——
`decl::EventExt`、`hook_name`、`install_all_for` 属于 `#[on_record_create]` 那一族，
新代码不应该用。

### 什么时候还该用 `hook!`

`hook!` 是**闭包**的语法糖，不是另一条注册路径：展开出来就是 `bind` / `bind_tagged`
本来接收的那个 `Fn(&mut E) -> BoxHookFuture`。它没有声明，因此没有 `module`，
也就无法被 `Selector` 按模块装配。

它的正确位置是：**一个用完即弃的闭包、没有业务状态、嵌在一个已经持有 `&mut AppHooks`
的辅助函数里**（比如测试夹具或插件注册函数）：

```rust
use std::sync::{Arc, Mutex};

use ferrobase_core::{AppHooks, ChainEvent, hook};

fn bind_audit(hooks: &mut AppHooks, digest: Arc<Mutex<Vec<String>>>) {
    hooks.on_record_create.bind_tagged("posts", 0, hook!(|event| [digest] {
        digest.lock().unwrap().push(event.record.id().to_owned());
        event.next().await
    }));
}
```

方括号里的名字每次调用 `clone` 一次，所以闭包仍是 `Fn`。

反过来，以下情况**不该**用它：需要 `self` 字段保存状态（用 `#[hook]` + `*_with_instance`）、
需要按模块/标签批量装配（用 `#[hook]`）、需要在声明点看到 `module`/`priority` 元数据
（用 `#[hook]`）。

## 路由：属性宏形态

### 两个入口，同一 `module`

```rust
use ferrobase_api::server::{Response, RouteContext};
use ferrobase_api::ApiError;

// 单点路由
#[ferrobase_hook_derive::route(module = "ops", GET, "/health")]
async fn health() -> &'static str {
    "ok"
}

#[derive(serde::Deserialize)]
struct ChargeInput {
    amount: i64,
}

// 分组（controller 是纯分组，无实例）
struct BillingRoutes;

#[ferrobase_hook_derive::controller(module = "billing", prefix = "/api/billing")]
impl BillingRoutes {
    /// 不取参数属性：方法本身就是 axum handler，可以拿整个上下文。
    #[get("/charges")]
    async fn list(ctx: RouteContext) -> &'static str {
        let _app = ctx.app();
        "list"                      // 业务逻辑自己写
    }

    /// 取参数属性：方法只看见已解析的值，返回类型固定为
    /// `Result<Response, ApiError>`（宏生成的 wrapper 是这个签名）。
    #[post("/charges")]
    async fn create(
        #[body] input: ChargeInput,
        #[query("dry_run")] dry_run: Option<bool>,
    ) -> Result<Response, ApiError> {
        let _ = (input.amount, dry_run);
        Ok(Response::empty())       // 业务逻辑自己写
    }
}
```

**controller 只是「具名的 RouteGroup」** —— 不建实例、不挂 `self`、不持依赖，方法也不能有
`self`（宏会报错）。这与 PocketBase 的做法一致（`record_crud.go:36` 的 handler 就是自由函数，
依赖从 `e.App` 取），也复用了已有的嵌套分组（`join_paths`）。

`#[controller]` 为类型生成 `BillingRoutes::routes()`，`#[route]` 为函数生成
`HEALTH_ROUTE()`；两者都产出 `RouteEntry`。

### 参数一览

| 位置 | 参数 | 必填 |
|---|---|---|
| `#[route]` | `module`、方法（`GET` 等）、路径 | ✅ |
| `#[route]` | `name`（诊断名） | ❌ |
| `#[controller]` | `module`、`prefix` | ✅ |
| 方法属性 | `#[get]` `#[post]` `#[put]` `#[patch]` `#[delete]` + 路径（参数段写 `{name}`） | ✅ |
| 参数属性 | `#[body]`、`#[param("name")]`、`#[query("name")]` | ❌ |

路径里只有 `{name}`（参数）与 `{*rest}`（catch-all）两种写法；`:id` 与裸 `*rest` 在 build 期被
`RouteTable::validate` 经 `parse_segment` 拒成 `BuildError::InvalidPath`，既不会被当成静态段，
也不会走到 axum 的 panic。

`auth` / `body_limit` / `rate_limit` 在 `#[route]` 的参数上被宏**显式拒绝**（报 "not wired yet"）；
`#[controller]` 只接受 `module` 与 `prefix`，写这三个键同样编译不过（unknown argument）。
`skip_activity_log` 不是合法参数；这几个是后续工作，不在本方案已交付的范围内。

**参数属性只在 `#[controller]` 的方法上合法** —— 这是 Rust 的硬约束：没有被外层宏剥离的自定义参数属性无法编译（实测 ``error: cannot find attribute `body` in this scope``，`tests/ui/body_outside_route.rs` 钉住）。`#[controller]` 会剥离它们，并为每个方法生成按值取参的 wrapper；`#[route]` 修饰的函数则按原样就是 axum handler，参数自己写提取器。

### 统一声明单元

两种形态都产出 `RouteEntry`，可放进同一集合、共用同一 `Selector`：

```text
pub struct RouteEntry {
    pub module: &'static str,
    pub method: String,        // 大写方法名，诊断用
    pub path: String,          // controller 已拼好 prefix
    pub handler: &'static str, // 诊断用，如 "BillingRoutes::list"
    pub spec: RouteSpec,       // 交给 builder
}
```

装配结果的形状：

```text
ops      GET   /health                    health
billing  GET   /api/billing/charges       BillingRoutes::list
billing  POST  /api/billing/charges       BillingRoutes::create
ok: 两种形态统一为 RouteEntry，共用 Selector 装配
```

### 装配：分开与合并都支持

```rust
use std::sync::Arc;

use ferrobase_api::hook_registry::{HookDecl, InstallCtx, Selector, Slot};
use ferrobase_api::route_decl::RouteEntry;
use ferrobase_api::server::ServerBuilder;
use ferrobase_core::{App, Config};

# use std::net::SocketAddr;
#
# fn new_app() -> App {
#     App::new(Config::new(
#         std::env::temp_dir().join("ferrobase-design-routes-assembly"),
#         SocketAddr::from(([127, 0, 0, 1], 0)),
#         true,
#     ))
# }
#
# struct BillingRoutes;
#
# #[ferrobase_hook_derive::controller(module = "billing", prefix = "/api/billing")]
# impl BillingRoutes {
#     #[get("/charges")]
#     async fn list() -> &'static str {
#         "list"
#     }
# }
#
# let decl = HookDecl {
#     id: "BillingHook",
#     module: "billing",
#     slot: Slot::RecordCreateSuccess,
#     tags: &[],
#     priority: 0,
#     install: Some(|_| {}),
#     build: None,
# };
# let decls = [&decl];

// `builder` 持有它自己那份 `App`，`InstallCtx` 借的是 `&mut App`：两个值，不能是同一份。
let mut app = new_app();
let mut builder = ServerBuilder::new(Arc::new(new_app()));

// ① 合并 —— 一个对象装 hook 与 route，各自累计报告
let mut ctx = InstallCtx::new(&mut app);
let hooks = ctx.install(&decls, &Selector::module("billing"));
let entries: Vec<RouteEntry> = BillingRoutes::routes();
let routes = ctx.install_routes(&mut builder, entries, &Selector::module("billing"));
let (hook_report, route_report) = ctx.finish_routes();
# assert_eq!((hooks, routes), (1, 1));
# assert_eq!(hook_report.installed_ids(), vec!["BillingHook"]);
# assert_eq!(route_report.registered[0].path, "/api/billing/charges");

// ② 分开 —— 只有入口不同，Selector 是同一个
let mut second = ServerBuilder::new(Arc::new(new_app()));
let report = ferrobase_api::route_decl::install_routes(
    &mut second,
    BillingRoutes::routes(),
    &Selector::module_under("billing"),
);
# assert_eq!(report.registered.len(), 1);
# assert!(report.conflicts.is_empty());
```

`App` 不依赖 `ServerBuilder` —— 合并入口把 `&mut ServerBuilder` 作为参数接收，而不是存字段。

`InstallCtx` 还有一个按模块名装配的便捷入口，等价于传 `&Selector::module(name)`：

```text
pub fn install_routes_module(
    &mut self,
    builder: &mut ServerBuilder,
    name: &'static str,
    entries: Vec<RouteEntry>,
) -> usize;   // 返回本次装上的条数，报告同样累计进 `finish_routes()`
```

hook 侧对应的两个便捷入口是 `install_module(name)` 与 `install_module_under(prefix)`；
route 侧只有一个精确匹配版本，子集匹配请直接传 `Selector::module_under(..)` 给 `install_routes`。

### 嵌套分组

`module` 用 `::` 表达层级，`prefix` 独立决定路径：

```rust
struct BillingRoutes;
struct RefundRoutes;

#[ferrobase_hook_derive::controller(module = "billing", prefix = "/api/billing")]
impl BillingRoutes {
    #[get("/charges")]
    async fn list() -> &'static str {
        "charges"
    }
}

#[ferrobase_hook_derive::controller(module = "billing::refunds", prefix = "/api/billing/refunds")]
impl RefundRoutes {
    #[get("/charges")]
    async fn list() -> &'static str {
        "refunds"
    }
}

// `module` 只是标签，`prefix` 决定路径，两者互不推导。
let billing = BillingRoutes::routes();
let refunds = RefundRoutes::routes();
assert_eq!(billing[0].module, "billing");
assert_eq!(billing[0].path, "/api/billing/charges");
assert_eq!(refunds[0].module, "billing::refunds");
assert_eq!(refunds[0].path, "/api/billing/refunds/charges");
```

路径拼接沿用 `join_paths` 的既有边界规则：

```rust
use ferrobase_api::server::join_paths;

assert_eq!(join_paths("/api", "/ping"), "/api/ping");
assert_eq!(join_paths("/api/", ""), "/api");
```

### 冲突检测

```text
pub struct RouteReport {
    pub registered: Vec<RegisteredRoute>,
    pub conflicts: Vec<RouteConflict>,
}

pub enum RouteConflict {
    /// 同 method + 同一路径（末尾 `/` 归一后比较）
    DuplicatePath {
        method: String,
        path: String,
        first: &'static str,
        second: &'static str,
    },
    /// 静态段与参数段占同一段位：/charges/new 与 /charges/{id} 争同一个字面值
    AmbiguousMatch {
        method: String,
        first: String,
        second: String,
    },
}
```

`AmbiguousMatch` 是真实事故来源：`/charges/new` 与 `/charges/{id}` 同时注册时，`new` 只能命中其中一条。axum 底层的 matchit 让静态段优先，所以 `new` 走静态路由、参数路由在这个字面值上不可达——注册顺序不改变结果。`first`/`second` 记的是声明顺序，不是角色：哪条是静态取决于具体那一对，别把 `first` 读成「静态的那条」。判定比「重叠」窄：同 method、段数相同，且只有一处静态/参数错位（`/a/{x}/c` 与 `/{y}/b/c` 有两处差异，不报）。

检测在装配期做，只报告、不失败：`install_routes` 从不返回错误，冲突只进 `RouteReport.conflicts`（这个类型只有 `is_empty()`，没有 `log_diagnostics`，不会自动打印）。同一 method、同一条路径字符串上的重复会在 build 期被 `RouteTable::validate` 拒成 `BuildError::DuplicateRoute`；只差末尾 `/` 的两条（`/x` 与 `/x/`）归一后同样报 `DuplicatePath`，但 build 不拦——axum 把它们当两条独立路由。`AmbiguousMatch` 没有 build 期对应物：两条都会装上，运行期静态段优先。PB 走标准库 `http.ServeMux`（`tools/router/router.go:131`）：重复 pattern 在注册时直接 panic，静态段同样优先——所以这里不是「和 PB 一样宽松」，而是把重复留成 build 期的 typed error、把重叠留成报告。

### 现有能力对照

| 现有 | 属性宏 | 关系 |
|---|---|---|
| `route_table().get(path, h)` | `#[route]` / `#[get]` | 同一张表；宏经 `RouteSpec` → `RouteTable::route`，不直接调 `get` |
| `RouteSpec::get(...)` | `#[route]` | 宏产出 `RouteSpec` |
| `RouteGroup::group(prefix)` | `#[controller(prefix)]` | 同语义 |
| `ServerBuilder::route_spec` | 装配入口 | 不变 |
| `FromRequest for RouteContext` | `ctx: RouteContext` 参数 | 提取器不受影响 |

**属性宏是纯增量**：底层仍走 `RouteSpec` 与 `RouteTable`，不替换任何现有路径。
