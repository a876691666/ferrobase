## 元数据与安装

### 模块名：显式必填，不用 `module_path!()`

```rust
# use ferrobase_core::Error;
# use ferrobase_core::events::RecordEvent;
# use ferrobase_core::hook_ctx::{Ctx, Hook};
#
# #[derive(Default)]
# struct SmtpAudit;
#
#[ferrobase_hook_derive::hook(module = "audit::smtp", RecordCreateSuccess, tags = ["posts"], default)]
impl Hook<RecordEvent> for SmtpAudit {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> { Ok(()) }
}
```

**为什么不自动推导**：实测 `module_path!()` 在生产库与测试二进制里格式不同 ——

```text
库 crate 内:   ferrobase_core::zz_probe::deeper   ← 带库 crate 名
测试二进制内:   zz_mp::inner                       ← 带的是测试 crate 名（zz_mp），不是库名
```

同一段代码，编译目标不同结果就不同，crate 改名还会静默影响所有匹配。所以模块名由用户显式写出，格式固定、可读、跨环境一致。

这条论证两侧都有断言：库侧是 `ferrobase-core/src/hook_ctx.rs` 的
`module_path_is_rooted_at_the_library_crate`，测试二进制侧是
`ferrobase-api/tests/design_surface.rs` 的
`module_path_differs_between_the_library_and_a_test_binary`。

### 命名规则

`module` 是一个自由字符串，宏**不做任何字符校验**——只有 `::` 有语义，它是层级分隔符，
`module_under(prefix)` 的边界就建立在它上面。其余字符只是名字的一部分：

```text
audit                 ← 顶层组
audit::smtp           ← audit 的子组
audit::smtp::greylist ← 更深一层
auth-001              ← 段内的 `-` 是合法字符（全仓 42 个 module 名含 `-`，约占四成）
search
```

仓库里的**约定**是小写、段内用 `_` 或 `-`、层级用 `::`；但这是风格，不是规则。
真实约束只有一条：`::` 决定 `module_under` 的匹配边界，所以别在段内写 `::` 想表达别的意思。

### `#[hook]` 接受的参数

| 参数 | 形状 | 必填 | 说明 |
|---|---|---|---|
| `module` | `module = "audit::smtp"` | ✅ | 装配时按它分组 |
| 槽位 | 位置参数，如 `RecordCreateSuccess` | ✅ | 恰好一个；`Slot` 的 88 项之一，字段名由它推导 |
| `tags` | `tags = ["posts", "docs"]` | ❌ | 每个 tag 绑一次 `bind_tagged`；不写则 `bind_handler`（对全部集合生效） |
| `priority` | `priority = 0` | ❌ | 缺省 0；数值小的先跑 |
| `default` | 旗标 `default` | ❌ | 声明带 installer，可被 `Selector` 装配 |
| `build` | `build = Self::from_app` | ❌ | 从 app 造实例；与 `default` 互斥 |

表以外的键会被拒绝：比如 `collection = "posts"` 报 ``unknown `#[hook]` argument `collection`; expected module, tags, priority, default or build``。

宏只作用于 `impl Hook<E> for T` 块，块里必须有 `call`，否则宏报错。作用在
`impl Middleware<E>` 上会在生成代码里露 `Hook::call` 而编译失败——环绕型走 `#[middleware]`。

### 装配入口：无参与显式两族

```rust
use ferrobase_api::hook_registry::{AppInstallExt, Selector};

# use ferrobase_core::events::RecordEvent;
# use ferrobase_core::hook_ctx::{Ctx, Hook};
# use ferrobase_core::{App, Config, Error};
#
# #[derive(Default)]
# struct AuditHook;
#
# #[ferrobase_hook_derive::hook(module = "audit", RecordCreateSuccess, default)]
# impl Hook<RecordEvent> for AuditHook {
#     async fn call(&self, _ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> { Ok(()) }
# }
#
# #[derive(Default)]
# struct SmtpAudit;
#
# #[ferrobase_hook_derive::hook(module = "audit::smtp", RecordCreateSuccess, tags = ["posts"], default)]
# impl Hook<RecordEvent> for SmtpAudit {
#     async fn call(&self, _ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> { Ok(()) }
# }
#
# let mut app = App::new(Config::new(
#     std::env::temp_dir().join("ferrobase-doc-metadata-and-selector"),
#     std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
#     true,
# ));
#
// ① 无参：走 inventory，枚举全二进制里所有 #[hook] 声明
let report = app.install_all();
let report = app.install_module("audit::smtp");
let report = app.install_module_under("audit");

// ② 显式：只装我手上这几个 decl
let decls = [&SMTP_AUDIT_RECORD_CREATE_SUCCESS_DECL, &AUDIT_HOOK_RECORD_CREATE_SUCCESS_DECL];
let report = app.install_hooks(&decls, &Selector::module("audit"));
let report = app.install_hooks_module("audit::smtp", &decls);
let report = app.install_hooks_module_under("audit", &decls);
```

两族跑的是**同一套** `Selector` 与同一套装配逻辑，区别只在**发现方式**：

| 场景 | 用 | 原因 |
|---|---|---|
| 应用层 `main` | 无参 `install_all()` | 一行装完所有已链接声明，不用维护 decl 列表 |
| 测试 / 语料场景 | 显式 `install_hooks(decls, selector)` | 同一测试二进制里有几百个场景的声明，无参入口会把别人的 handler 也装进来 |
| hook 与 route 一起装 | `InstallCtx`（见路由一节） | 一个对象累计两份报告 |

`AppInstallExt` 需要 `use ferrobase_api::hook_registry::AppInstallExt;`（或 `ferrobase_api::AppInstallExt`）；
它同时为 `App` 与 `&mut App` 实现，所以 `app.install_all()` 与 `(&mut app).install_all()` 都行。

### Selector

```text
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModuleMatch {
    Exact(&'static str),
    Under(&'static str),      // 前缀 + :: 边界
}

#[derive(Clone, Debug, Default)]
pub struct Selector {
    modules: Option<Vec<ModuleMatch>>,
    ids: Option<Vec<&'static str>>,
    slots: Option<Vec<Slot>>,
    tags: Option<Vec<&'static str>>,
    /// 只有 `none()` 把它设成 `true`；它表达的「空集」不是靠把某一维设空。
    never: bool,
}

impl Selector {
    pub fn all() -> Self;
    pub fn none() -> Self;                           // 空集；or 的单位元
    pub fn module(m: &'static str) -> Self;          // 精确
    pub fn module_under(p: &'static str) -> Self;    // 子集
    pub fn id(id: &'static str) -> Self;
    pub fn slot(slot: Slot) -> Self;
    pub fn tag(tag: &'static str) -> Self;

    pub fn or_module(self, name: &'static str) -> Self;

    /// 是否有 `module` 以外的维度被约束（路由/中间件安装器据此拒绝装不了的选择器）。
    pub fn constrains_non_module_dimensions(&self) -> bool;

    /// 未指定维度 = 不限；多维度 = AND
    pub fn matches(&self, decl: &HookDecl) -> bool;

    pub fn and(self, other: Self) -> Self;
    pub fn or(self, other: Self) -> Self;
}
```

这个块是签名草图而非程序：字段私有，测试无法对它做形状断言。`none()` 与
`or` / `and` / `or_module` 的语义由 `hook_registry.rs` 的单元测试
`none_is_the_identity_of_or_and_annihilates_and` 钉住，`constrains_non_module_dimensions`
由 `selector_matrix.rs` 的 `constrains_non_module_dimensions_reports_what_routes_can_use`
钉住，其余构造器与 `matches` 由 `design_surface.rs` 的 `selector_surface` 做形状检查。

`none()` 匹配空集，同时是 `or` 的单位元：`none().or(x)` 与 `x` 命中完全相同的声明，
`none().and(x)` 则什么都不匹配（`and` 遇到 `none()` 直接吸收）。`or_module(x)` 是同一类
放宽，所以 `none().or_module("a")` 也等价于 `module("a")`——它内部同样清掉 `never`，
否则会出现「用 `or` 能放宽、用 `or_module` 不能」的分裂。

空集是靠私有的 `never` 标记表达的，而不是像旧实现那样把某一维设成空列表：空列表在
`or` 合并时会把那一维**关死**，于是 `none().or(module("a"))` 退化成谁都不匹配，
恰恰丢掉了单位元性质。

`and` / `or` 的主体都是逐维度合并候选值；区别只在 `none()`：`or` 把它当单位元直接返回
另一侧，`and` 把它当零元直接返回 `none()`。所以语义是
**维度之间 AND，同一维度内多值 OR** —— `module("audit").or(module("billing"))` 收下
两个模块的声明；`module("audit").or(tag("posts"))` 仍然是「audit 且带 posts」。
真要「模块或标签」，装两次。

`Under` 的边界必须由 `::` 保证，否则 `audit` 会误匹配 `auditx`：

```rust
# use ferrobase_api::hook_registry::ModuleMatch;
#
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
#
# assert!(module_matches("audit", &ModuleMatch::Exact("audit")));
# assert!(module_matches("audit", &ModuleMatch::Under("audit")));
# assert!(module_matches("audit::smtp", &ModuleMatch::Under("audit")));
# assert!(!module_matches("auditx", &ModuleMatch::Under("audit")));
```

实测断言：

```text
ok: exact/under 语义分离，:: 边界生效
  module("audit")        → ["audit_c"]                        （精确只命中自己）
  module_under("audit")  → ["audit_c","audit_smtp","audit_db"]（含 :: 后代）
  module_under("audit")  ✗ 不含 "audit_x"                      （auditx 非子集）
```

### 声明与收集

属性宏为每个 `#[hook]` 属性生成一个 `pub const` 声明：

```text
pub struct HookDecl {
    pub id: &'static str,
    pub module: &'static str,
    pub slot: Slot,
    pub tags: &'static [&'static str],
    pub priority: i32,
    /// `default` 那一支：只拿到注册表。
    pub install: Option<fn(&mut AppHooks)>,
    /// `build =` 那一支：需要一个 `&App`。
    pub build: Option<&'static dyn ErasedBuild>,
}

inventory::collect!(HookDecl);
```

两个绑定字段为什么不合并成一个：`install` 只有 `&mut AppHooks`，而 `build` 需要先读
`&App` 再造实例。`App` 把注册表放在 `Arc<AppHooks>` 后面，读 app 与写注册表**不能同时**
持有，所以 `build` 必须是「先读、后写」两阶段，落在一个单独的 trait 上：

```text
pub trait ErasedBuild: Send + Sync {
    /// 读 app 造实例，然后绑定。
    fn bind(&self, app: &mut App);
}
```

`HookDecl` 是类型无关的（`slot` 是运行时值），而 `impl Hook<RecordEvent>` 闭包里的
事件类型是编译期的，`HookDecl` 无法命名它。**这就是 `build` 存 trait object 的原因**：
宏为每个带 `build =` 的 `#[hook]` 生成一个零尺寸类型实现 `ErasedBuild`，具体事件类型
被捕获在那个 impl 里；声明侧只留一个 `&'static dyn ErasedBuild`。仓库里没有「按事件
类型擦除的 hook trait」这个东西，擦除只发生在 `build` 这一支。

`inventory` 在这里是可控的：**它只负责收集，装配由 `Selector` 决定**。收集范围是全二进制，
但装不装由调用方用 `Selector` 判定，所以测试不会互相污染——前提是测试用显式入口，
而不是 `install_all()`。
