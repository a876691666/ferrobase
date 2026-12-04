### 装配入口（`AppInstallExt`）

```text
pub trait AppInstallExt {
    /// 任意条件（显式 decl）。
    fn install_hooks(&mut self, decls: &[&HookDecl], selector: &Selector) -> InstallReport;
    fn install_hooks_module(&mut self, name: &'static str, decls: &[&HookDecl]) -> InstallReport;
    fn install_hooks_module_under(&mut self, prefix: &'static str, decls: &[&HookDecl]) -> InstallReport;

    /// 全二进制（inventory）。
    fn install_all(&mut self) -> InstallReport;
    fn install_module(&mut self, name: &'static str) -> InstallReport;
    fn install_module_under(&mut self, prefix: &'static str) -> InstallReport;
}
```

底层是两个**自由函数**，不是 trait 方法：

```text
/// 只拿注册表：带 `build` 的声明在这条路径上不可达，整条跳过。
pub fn install(hooks: &mut AppHooks, decls: &[&HookDecl], selector: &Selector) -> InstallReport;
/// 拿整个 app：`build =` 这条臂只有在这里才可达。
pub fn install_with_app(app: &mut App, decls: &[&HookDecl], selector: &Selector) -> InstallReport;
```

`App` 上的六个方法全部经 `install_with_app`，所以 `build =` 在这条路径上生效；
`App::new` **不自动装** —— 现有契约是「装两次会绑两次」，自动装加显式调用会重复绑定。

带 `build` 的声明在两条路径上都以 `build` 胜出：`install_with_app` 调它的 `bind`，
自由函数 `install` 则整条跳过，而不是退回 `install` 字段——同一份声明不会因为入口
不同就绑上两个不同实现。跳过是**静默**的：`report.installed` 里没有它，也没有一行
日志说明它被跳过，但它仍参与冲突检测（所以它可能出现在 WARN 行里，冲突是声明自身的
属性，与怎么绑无关）。既无 `install` 也无 `build` 的声明（没有 `default` 的有状态
handler）在任何入口都不会被装，只能通过生成的 `{type}_with_instance_{slot}` 显式绑定。

**两个同名的 `install_all`，别混：**

- `AppInstallExt::install_all(&mut self)` —— 装的是本文这套 `#[hook]` 生成的 `HookDecl`；
- `ferrobase_api::decl::install_all(hooks: &mut AppHooks)` —— 装的是旧
  `#[on_record_create]` 等宏提交的 `HookRegistration`（另一份 `inventory` 集合），
  只拿注册表，和 `#[hook]` 的声明集互不相交。

`InstallCtx` 是 hook + route 的合并入口（`install_routes` 见路由一节）：

```rust
use ferrobase_api::hook_registry::{InstallCtx, Selector};

# use std::net::SocketAddr;
#
# use ferrobase_api::hook_registry::{HookDecl, Slot};
# use ferrobase_core::{App, Config};
#
# let mut app = App::new(Config::new(
#     std::env::temp_dir().join("ferrobase-design-install-ctx"),
#     SocketAddr::from(([127, 0, 0, 1], 0)),
#     true,
# ));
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

let mut ctx = InstallCtx::new(&mut app);
let hooks: usize = ctx.install(&decls, &Selector::module("billing"));
let (hook_report, route_report) = ctx.finish_routes();
# assert_eq!(hooks, 1);
# assert_eq!(hook_report.installed_ids(), vec!["BillingHook"]);
# assert!(route_report.registered.is_empty());
```

`InstallCtx::install` 内部走 `install_with_app`，所以 `build =` 声明在这里
**能**装上。会跳过 `build` 声明的只有自由函数 `install(&mut AppHooks, ...)`。

### `InstallReport`

```text
#[derive(Clone, Debug, Default)]
pub struct InstallReport {
    /// 装了什么，按输入声明顺序；每一行带着 module/slot/tags/priority。
    /// （`install_all` 的输入是 `inventory` 的链接顺序，不是源码顺序。）
    pub installed: Vec<InstalledHook>,
    /// 同槽、同 tags 的干扰：优先级相同即顺序未定（`UndefinedOrder`），
    /// 优先级不同且模块不同才是 `CrossModule`。
    pub conflicts: Vec<Conflict>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InstalledHook {
    pub id: &'static str,
    pub module: &'static str,
    pub slot: Slot,
    pub tags: &'static [&'static str],
    pub priority: i32,
}

impl InstallReport {
    pub fn installed_ids(&self) -> Vec<&'static str>;
    pub fn diagnostic_lines(&self) -> Vec<String>;
    pub fn log_diagnostics(&self);
    pub fn is_empty(&self) -> bool;
}

#[derive(Clone, Debug)]
pub struct Conflict {
    pub slot: Slot,
    pub kind: ConflictKind,
}

#[derive(Clone, Debug)]
pub enum ConflictKind {
    UndefinedOrder { a: &'static str, b: &'static str },
    CrossModule { a: &'static str, b: &'static str, a_module: &'static str, b_module: &'static str },
}
```

`installed` 不是 id 列表：诊断要的 module/slot/tags/priority 全在里面，
测试要只看 id 时用 `installed_ids()`（`Vec<&'static str>`）。

### 应用层

```rust,no_run
use std::sync::Arc;

use ferrobase_api::hook_registry::AppInstallExt;
use ferrobase_api::server::ServerBuilder;
use ferrobase_core::App;

# use std::net::SocketAddr;
# use ferrobase_core::Config;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    # let http_addr = SocketAddr::from(([127, 0, 0, 1], 8090));
    # let config = Config::new(
    #     std::env::temp_dir().join("ferrobase-design-app-layer"),
    #     http_addr,
    #     true,
    # );
    let mut app = App::new(config);
    app.install_all();                  // 全二进制装配；必须在 bootstrap 之前：on_bootstrap 在这一步触发
    app.bootstrap().await?;

    let app = Arc::new(app);
    app.install_self_handle(&app);

    let mut builder = ServerBuilder::new(Arc::clone(&app));
    builder.bind_addr(http_addr);
    builder.serve().await?;
    Ok(())
}
```

> 目前 `ferrobase-cli` 里没有任何 `#[hook]` 声明（也未依赖 `ferrobase-hook-derive`），所以
> `install_all()` 在真实二进制里暂时无可装之物。上面这段是"一旦应用层声明了 hook，
> `main` 应该长这样"的写法，不是现状描述。

### 诊断输出

`install` / `install_with_app` 返回前都会调一次 `report.log_diagnostics()`：
`installed` 非空时先一行 `installed N hook(s):`，随后每条已装声明一行 INFO；为空时
INFO 只有一行 `installed 0 hook(s)`；`conflicts` 每条一行 WARN。声明行（也是 `diagnostic_lines()`
返回的行）的格式是「module，三个空格，slot 字段名，一个空格，tags，` prio `，优先级，
三个空格，handler 名」；无 tag 时 tags 整段为空，多 tag 写成 `[a,b]`（逗号分隔、无空格）。
下面是 `AuditHook`/`Sanitize`（`audit`、`[posts]`、prio 0）、`SearchIndex`（`search`、
`[docs]`、prio 0）、`IndexSync`（`index`、`[docs]`、prio -10）一次装配的消息文本：

```text
installed 4 hook(s):
     audit   on_record_create_success  [posts] prio 0   AuditHook
     audit   on_record_create_success  [posts] prio 0   Sanitize
     search   on_record_create_success  [docs] prio 0   SearchIndex
     index   on_record_create_success  [docs] prio -10   IndexSync
conflict on on_record_create_success: `AuditHook` and `Sanitize` share tags and priority — order undefined
conflict on on_record_create_success: `search` (SearchIndex) and `index` (IndexSync) both bind it
```

注意 `[posts]` 前面是**两个**空格：`tags` 变量自带一个前导空格，再拼上格式串里的那一个；
无 tag 的行因此是 `... prio 0`（slot 与 `prio` 之间两个空格）。模块名不补齐。

模块名与 handler 名出现在日志里，一眼能看出是哪个组装的。上面是**消息文本**：
`INFO`/`WARN` 前缀由 `tracing` 的 subscriber 逐条加在每条事件前面，不是只加在头部——
CLI 用的 `console_log::format_log` 给每条事件加 `INFO ` / `WARN ` 前缀、不带时间戳，
`tracing_subscriber::fmt` 的默认格式还会带时间戳与 target。
