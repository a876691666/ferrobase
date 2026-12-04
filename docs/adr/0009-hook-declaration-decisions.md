# ADR 0009 — Hook 声明式绑定：对齐裁决

**状态**：已接受
**日期**：2026-12-04
**取代**：[ADR 0008](0008-hook-declaration-constraints.md) 的 D1、D2 两条
**相关**：[DESIGN.md](../hooks/DESIGN.md)、[对齐审计](../../.scratch/hook-alignment/AUDIT.md)、[裁决详述](../../.scratch/hook-alignment/DECISION.md)、[工作项](../../.scratch/hook-alignment/WORKITEMS.md)

## 背景

`DESIGN.md` 定稿后实现完成，审计发现 14 处未对齐。其中 4 项需要决策：

| 编号 | 问题 |
|---|---|
| W1 | handler 配置怎么从 app 构造（`build=` 未实现） |
| W2 | 装配入口（`install_all()` 未实现） |
| W3 | `ctx.db()` / `ctx.logger()` 缺失 |
| W4-4 | 安装诊断日志与 `InstallReport` 信息量 |

**裁决原则**：不计成本，选技术最正确的方案。

ADR 0008 曾判定 W1 和 W2「技术不可行」。**那两条判断经实测证伪**，本 ADR 记录正确结论。

## 决策

### W1 — 实现 `build = Self::from_app`

**否决的错误推理**：ADR 0008 D1 认为 `&App` 与 `&mut AppHooks` 无法同时持有，
所以 `build=` 不可实现。

**实测推翻**：`App.hooks` 是 `Arc<AppHooks>`（`app.rs:1226`），`hooks_mut()` 走 `Arc::make_mut`。
真正的要求不是「同时持有」，而是「**借用不重叠**」：

```rust
let instance = build(app);        // &App 借用，表达式结束即释放
let hooks = app.hooks_mut();      // &mut 借用，此时无其他借用
```

已用 `cargo check` 验证通过。

**实现方案**：`HookDecl` 增加 `build: Option<&'static dyn ErasedBuild>` 字段
（`ErasedBuild::bind(&self, app: &mut App)`；最终形状见文末「修正记录」），
与现有 `install` 并存。`install` 函数改为两阶段：先构造、后绑定。

> 下面这段是当时的**推演过程**，不是最终形状。最终实现是「宏生成一个零尺寸类型
> 实现 `ErasedBuild`」，而不是文中推演的 `fn(&App) -> Handler<E>`——因为
> `build = Self::from_app` 之后，宏自己就握有具体的事件类型，不需要把 `Handler<E>`
> 通过 `HookDecl` 擦除。保留推演是为了记录当时的取舍。

**`ErasedHook` 不需要新建**——擦除基建已存在：`AsyncHandlerFn<E>` 就是
`Arc<dyn for<'a> Fn(&'a mut E) -> BoxHookFuture<'a> + Send + Sync>`（`async_hooks.rs:200`），
`Handler<E>` 已携带它（`:264`）。

所以 `build` 的返回类型可以是 `Handler<E>`，而不是 `Box<dyn ErasedHook>`：

```rust
pub build: Option<fn(&App) -> HandlerForSlot>,   // 具体形状见下
```

难点在**类型参数 E**：`HookDecl` 是类型无关的（`slot: Slot` 是运行时值），
但 `Handler<E>` 按事件类型参数化。

两条路：
1. **按 slot 分组存放**：`HookDecl` 存 `fn(&App) -> ErasedHandler`，
   其中 `ErasedHandler` 是「已经知道 E、擦除成统一形状」的枚举或 trait object
2. **让 `build` 直接产出 `Box<dyn Fn() -> Handler<E>>` 的擦除版**，
   在安装时用 slot 的运行时值分派到对应的具体类型

方案 1 更直接：定义
```rust
pub trait ErasedBuild: Send + Sync {
    fn bind(&self, app: &mut App) -> HandlerId;
}
```
宏为每个 `#[hook]` 生成一个实现该 trait 的零尺寸类型，`build` 返回 `&'static dyn ErasedBuild`。
这样 `HookDecl` 保持类型无关，E 的具体类型被捕获在生成的 impl 里。

**这是 W1 的真实工作量**：一个 `ErasedBuild` trait + 宏侧生成实现。

**后果**：
- 设计 `:198-224` 成立
- `default` **没有**退化为 `build = |_| Default::default()` 的语法糖：实现里它仍然
  单独生成一个 `install` 闭包（`lib.rs` 的 `default` 分支），三个概念（无参默认、
  `build=`、宏内部路径）依旧存在。这个概念收敛**没有做**，只做了两者的互斥校验。
  留作已知债务：真要收敛，需要让 `default` 也走 `ErasedBuild`，并在
  `HookDecl` 里删掉 `install` 字段。
- 120 个已迁移语料文件不受影响（decl 由宏生成，用户不写）

---

### W2 — 补 `inventory` 收集，实现无参 `install_all()`

**否决的错误推理**：ADR 0008 D2 认为全局收集会污染测试。

**实测推翻**：仓库里**已有一个可工作的 `inventory` 机制**（`decl.rs:535`），
被 `tests/decl_hooks.rs`、`tests/mailer_record_hooks.rs` 使用且全部通过。

隔离机制是「**收集全局、装配局部**」：`inventory` 收集全二进制的 decl，
但每个测试有自己的 `App` 实例，装到各自的 `AppHooks` 上。
这正是设计 `:364` 原本的论证。

**实现方案**：`#[hook]` 展开时追加 `__hook_submit!`；
`AppInstallExt` 补 `install_all()` / `install_module()` / `install_module_under()` 三个无参入口，
内部用 `inventory::iter::<HookDecl>()` 枚举，走现有 `Selector` 过滤。

**保留**现有显式传参入口（`install_hooks(decls, selector)`）：两者用途不同，
显式传参适合「只装我声明的」，无参适合应用层一行装完。

**后果**：
- 设计 `:279-292` / `:391-399` 成立
- 应用层 `main` 可一行装完
- 同一二进制内所有 decl 互相可见——这对生产是正确行为

---

### W3 — 补 `ctx.db()`；`ctx.logger()` 保留统一入口但实现走 `tracing`

**`ctx.db()`**：`App::db()` 存在（`app.rs:2281`），纯转发。但签名应返回
`Result<&Database, Error>` 而非设计写的裸 `Db`——因为 `ctx.app()` 本身返回 `Result`
（事件可能不携带 app handle）。

**`ctx.logger()`**：不能简单转发，因为 `App` 上没有 `logger()`，日志走 `tracing`
（`app.rs` 有 37 处调用）。

但**也不该让用户手写 `tracing::info!`**——那会破坏设计「基建参数从 ctx 取」的统一入口。

正确做法是提供薄包装 `Ctx::logger() -> HookLogger`，内部转发到 `tracing`
并自动附加 `module` / `hook` 结构化字段：

```rust
pub struct HookLogger {
    module: &'static str,
    hook: &'static str,
}
impl HookLogger {
    pub fn info(&self, msg: impl Display) {
        tracing::info!(module = self.module, hook = self.hook, "{msg}");
    }
}
```

**这比手写 `tracing!` 更好**：日志自动带 module 与 hook id，
与设计的诊断承诺 `:404-410`「模块名出现在日志里，一眼能看出是哪个组装的」直接对上。

**代价**：`Ctx` 需要携带当前 hook 的标识（目前只有 `event` 和 `app` 两个字段），
从 2 字段变 3 字段。这是 W3 的真实工作量。

---

### W4-4 — 补 `tracing` 诊断输出 + 富 `installed`

在 `install` 里按设计 `:404-410` 的格式逐条输出 INFO（每条 decl 一个事件），
冲突用 WARN。

`InstallReport.installed` 从 `Vec<&'static str>` 改为 **`Vec<InstalledHook>`**
（一个含 `id` / `module` / `slot` / `tags` / `priority` 的快照结构）。

#### 修正记录（实现期推翻本条原裁决）

本 ADR 最初写的是 `Vec<&'static HookDecl>`，理由是「`HookDecl` 已含全部元数据且
`'static`，零拷贝，比新建 `InstalledHook` 更省」。**该理由不成立**：

`install(decls: &[&HookDecl], ...)` 的签名允许**栈上构造**的声明——测试与
`install_failure_paths` 一直是这么用的。一旦 `InstallReport` 持 `&'static HookDecl`，
每一个这样的调用点都会编译失败（`E0597: does not live long enough`），
实测一次就打破了 4 个测试。为迁就报告类型而强迫所有声明 `'static`，
是把一个附带产物倒过来约束主 API。

`InstalledHook` 拷贝 5 个 `&'static str`/`Slot`/`i32` 字段，本身仍全是 `'static`，
报告不引入任何生命周期约束；代价是每次安装几十字节的拷贝，可忽略。

**后果**：`InstallReport.installed` 的元素类型变更是破坏性的。为降低噪声，
同时提供 `installed_ids() -> Vec<&'static str>`（最常见用法）与
`diagnostic_lines() -> Vec<String>`（渲染设计 `:404-410` 的表格行）。

## 后果汇总

### 正面

- 设计的四个能力缺口全部补齐，`DESIGN.md` 可恢复为权威参考
- `default` 与 `build=` 互斥有编译期校验（概念收敛本身未做，见上）
- 日志与诊断统一走 `tracing` 且自动带结构化字段，可观测性强于设计原本的描述
- 四条错误推理被记录在案，避免后人重犯（ADR 0008 保留但标记 superseded）

### 负面

- `HookDecl` 与 `InstallReport` 都是公共 API，本次变更破坏性
- `ErasedHook` 的类型擦除是新基建，RPITIT 非 dyn-compatible 的限制需要仔细绕过
- `Ctx` 增加字段，`Hook` trait 可能需要暴露标识
- 工作量显著：四个子项都涉及公共结构变更

### 中立

- 显式传参入口保留，与无参 `install_all()` 并存（两种用途）

## 替代方案

**放弃属性宏，回到闭包 + `bind_tagged`。**

审计数据部分支持：语料迁移后 `bind_tagged` 从约 200 处降到 12 处，
且那 12 处都有技术理由（同步 Hook、测试夹具签名、自定义 AsyncHook）。
属性宏的真实收益「自动安装」在 W2 未实现前不成立。

**否决**：`#[hook]` 在业务状态上确有优势（struct 字段 vs 闭包捕获 `Arc`），
语料 120 文件已迁移、393 测试全绿。本 ADR 的四项补齐后，
属性宏的收益（自动安装 + 声明点集中 + 类型安全状态）将全部兑现，回退不划算。

## 验证记录

裁决所依据的技术前提均已实测：

| 前提 | 命令 | 结果 |
|---|---|---|
| `App.hooks` 是 `Arc` | `grep -n "hooks: Arc<AppHooks>" crates/ferrobase-core/src/app.rs` | `1226` |
| 两阶段借用可行 | 临时探针 `cargo check` | 通过（已清理） |
| `inventory` 依赖已在 | `grep inventory crates/ferrobase-api/Cargo.toml` | 已声明 |
| `inventory` 有可用先例 | `grep -rn "install_all(app.hooks_mut())" crates/ferrobase-api/tests/` | 多处 |
| `App::db()` 存在 | `grep -n "pub fn db(&self)" crates/ferrobase-core/src/app.rs` | `2281` |
| 无 `Logger` 类型 | `grep -rn "pub struct Logger" crates/ferrobase-core/src/` | 无 |
| 日志走 `tracing` | `grep -c "tracing::" crates/ferrobase-core/src/app.rs` | `37` |

## 参考

- [裁决详述](../../.scratch/hook-alignment/DECISION.md) — 每项的实施方案与验收标准
- [对齐审计](../../.scratch/hook-alignment/AUDIT.md) — 14 项明细
- [工作项](../../.scratch/hook-alignment/WORKITEMS.md) — 分组与执行顺序
- [术语表](../../.scratch/hook-alignment/GLOSSARY.md) — 领域词汇
- [ADR 0008](0008-hook-declaration-constraints.md) — 被取代的错误判断（保留供追溯）
