# ADR 0008 — Hook 声明式绑定的实现约束

**状态**：**已被 [0009](0009-hook-declaration-decisions.md) 取代**（D1 与 D2 两条判断经实测证伪）
**日期**：2026-12-04
**相关**：[DESIGN.md](../hooks/DESIGN.md)、[对齐审计](../../.scratch/hook-alignment/AUDIT.md)

## 背景

`DESIGN.md`（633 行）是 2026-12-04 定稿的 hook 声明式绑定方案。
实现完成后审计发现 14 处未对齐，其中 4 项是能力缺口——用户照抄设计文档会**编译失败**。

本 ADR 记录那些「设计与实现必须有一边改」的分歧，以及每条的技术根因。
它不重复审计明细（见 `AUDIT.md`），只固化决策与其理由。

## 决策

### D1 — ~~`HookDecl.install` 收 `&mut AppHooks`，不收 `&App`~~ ❌ 已证伪

**设计**：`build: fn(&App) -> Box<dyn ErasedHook>`
**实现**：`install: Option<fn(&mut AppHooks)>`

**理由**：`AppHooks` 是 `App` 的字段。安装时需要 `&mut AppHooks` 写注册表；
若要同时传 `&App` 让 `build` 读配置，就是同一结构体的可变借用与不可变借用并存
——Rust 借用规则不允许，与 `RefCell` 方案相比引入运行时开销与 panics 风险。

> **⚠️ 本判断错误（2026-12-04 复盘）**：`App.hooks` 实际是 `Arc<AppHooks>`（`app.rs:1226`），
> 且 `hooks_mut()` 走 `Arc::make_mut`。关键是**两步借用不同时发生**即可：
> `let instance = build(app);` 结束后借用已释放，再 `app.hooks_mut()` 完全合法。
> 已实测 `cargo check` 通过。见 ADR 0009。

**后果**：
- `#[hook(..., build = ...)]` 不可实现，设计 `:198-224` 整节失效
- 配置型 handler 必须走 `*_with_instance_*` + 调用方构造，该路径**绕过 Selector**，
  无法按 module 批量装
- `#[hook(..., default)]` 成为无配置 handler 的唯一捷径（设计里原本没有这个标记）

**未决**：是否接受上述后果（见 WORKITEMS W1）。

---

### D2 — ~~`#[hook]` 不提交 `inventory`，装配显式传 decl~~ ❌ 已证伪

**设计**：`inventory::collect!(HookDecl)`，据此提供无参 `app.install_all()`
**实现**：只生成 `pub const *_DECL`，三个安装入口都要求传 decl 数组

**理由**：
1. `inventory` 是全局状态。设计 `:364` 论证「收集全局但不污染，因为装不装由 Selector 决定」
   ——这只覆盖了**装配**，没覆盖**收集**。同一测试二进制内多个测试的 decl 会互相可见，
   任何依赖「全局清单」的断言（如 `install_all()` 的 count）都会跨测试耦合。
2. 既有决策 `:17` 是「装配一律显式」，理由是「装两次会绑两次」（`decl.rs:170`）。
   无参 `install_all()` 会让「装了哪些」脱离调用点的可见性。

> **⚠️ 本判断错误（2026-12-04 复盘）**：仓库里**已经有一个可工作的 `inventory` 机制**
> （`decl.rs:535` 的 `install_all`），被 `tests/decl_hooks.rs` 等多个测试使用且全部通过。
> 隔离成立的机制是「收集全局、装配局部」：每个测试有自己的 `App` 实例。
> 设计 `:364` 原本就是对的。见 ADR 0009。

**后果**：每处安装要写 decl 名；应用层无法「一行全装」。

**注意**：这与「显式安装」不矛盾——显式指「不自动装」，与「要不要传数组」是两件事。
若采用本决策，设计 `:279-293`/`:366-389`/`:391-399` 需改写。

**未决**：是否启用 `inventory`（见 WORKITEMS W2）。

---

### D3 — `Ctx` 只有两个字段，没有 `Flow`

**设计**：`Ctx { event, app, flow }` + `enum Flow { Drove, Pending, Stopped }`
**实现**：`Ctx { event, app }`

**理由**：设计自身矛盾。`:14` 决策「链驱动 = handler 显式 `ctx.next().await`」，
`:631` 已知取舍「不支持 `Flow` 自动驱动」——两处都说不自动驱动，`:47-54` 却定义了 `Flow` 三态。

实现选择了「显式驱动」，`Flow` 是残留。

**后果**：设计文档 `:47-54` 应删除。**实现正确，无需改代码。**

---

### D4 — trait 方法用 RPITIT，不用 `async fn`

**设计**：`async fn call(&self, ctx: &mut Ctx<'_, E>) -> Result<()>`
**实现**：`fn call(&self, ctx: &mut Ctx<'_, E>) -> impl Future<Output = Result<(), Error>> + Send`

**理由**：MSRV 1.89 下 `async fn` in trait（AFIT）不能附加 `+ Send` bound，
而 hook 必须可跨线程调度。RPITIT 是当前唯一能表达「返回 future 且 Send」的写法。

**后果**：用户侧**无感知**（`impl` 里仍可写 `async fn call`，编译器自动转换）。
仅设计文档的 trait 定义需更新。

---

### D5 — `Ctx::db()` 可实现，`Ctx::logger()` 需先定日志风格

**设计**：`pub fn db(&self) -> Db` + `pub fn logger(&self) -> &Logger`

**实测**：
- `App::db() -> &Database` 存在（`app.rs:2281`）→ `Ctx::db()` 可一行转发
- `App` 上**没有** `logger()` 访问器；日志走 `tracing` 宏（`app.rs:2129` 等）

**理由**：`ctx.logger().info(...)` 与现有的 `tracing::info!` 是两种不兼容的日志风格。
补 `ctx.logger()` 意味着要新定义 `Logger` 类型，并决定它与 `tracing` 的关系
（包装？并存？替代？）——这不是纯转发，而是一个日志架构决策。

**后果**：设计 `:103`、`:165` 的示例无法照抄。

**未决**：见 WORKITEMS W3。

---

## 后果

### 正面

- 四条「必要差异」（D1/D3/D4/D5 的 db 部分）有了书面理由，不再靠代码注释考古
- 审计把「能力缺口」与「文档过时」分开了：D3/D4 是纯文档问题，D1/D5 是真缺口

### 负面

- `DESIGN.md` 目前有 14 处与实现不符，用户照抄会失败。在文档修正前，
  它不能被当作权威参考
- `#[hook]` 的 `default` 标记是设计外的第三态，增加了概念负担
- 配置型 handler（需要读 settings 的场景）目前只能绕过 Selector 手工装

### 中立

- `hook!` 宏保留但语料中已无使用（设计明确要求保留，见 WORKITEMS W6）

## 替代方案

**整体放弃属性宏，回到闭包 + `bind_tagged`**（`hooks.on_x.bind_tagged(tag, prio, closure)`）。

审计数据支持这个选项：
- 语料迁移 120 个文件后，`bind_tagged` 从约 200 处降到 12 处，但**每处都有技术理由**
  （同步 Hook、测试夹具签名、自定义 AsyncHook）
- 属性宏的真实收益是**自动安装 + 声明点集中**，而 `install_all()` 未实现（D2），
  自动安装这个卖点目前不成立

**否决理由**：`#[hook]` 在业务状态上确有优势（struct 字段 vs 闭包捕获 `Arc`），
且语料 120 文件已迁移完成、393 测试全绿。回退成本高于修文档成本。

## 参考

- [对齐审计](../../.scratch/hook-alignment/AUDIT.md) — 14 项明细与复现命令
- [工作项](../../.scratch/hook-alignment/WORKITEMS.md) — 分组与裁决清单
- [DESIGN.md](../hooks/DESIGN.md) — 原始设计
