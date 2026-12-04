# Hook 声明式绑定 — 最终方案

**状态**：已定稿；**2026-12-04 第三轮校正**：文档按章节拆入 `parts/` 并作为 doctest 编译，
每个 `rust` 块都在 `cargo test -p ferrobase-api --doc` 下编译；散文断言已逐条对照代码核对
**日期**：2026-12-04
**基线**：`crates/ferrobase-core/src/hook_ctx.rs`、`crates/ferrobase-api/src/hook_registry.rs`、`crates/ferrobase-hook-derive/src/lib.rs`
**裁决**：[ADR 0009](../../adr/0009-hook-declaration-decisions.md)；与本文冲突时以 ADR 与代码为准

## 决策摘要

| 维度 | 决定 | 理由 |
|---|---|---|
| 绑定入口 | **属性宏**（`#[hook]` 作用于 `impl` 块） | `impl` 是 item，属性可用；配置贴在声明点 |
| 业务状态 | `impl` 块的 `self` 字段 | 编译期类型安全，测试可直接断言 |
| 构造 | `default`（零元）或 `build = path`（从 app 读配置），**二者互斥** | 无状态走前者，要配置走后者；两种构造方式不并存于一个声明 |
| 基建参数 | `ctx` 首参注入 | 统一入口，无需 downcast |
| 可变状态 | `Mutex` 或 `channel` | `&self` 强制；channel 去掉锁 |
| 链驱动 | handler 显式 `ctx.next().await` | 与 PB `e.Next()` 同语义；环绕型必需 |
| 元数据 | 保留；**不驱动链**，但驱动装配与顺序 | `module`/`tags`/`slot` 参与 `Selector` 选择，`priority` 决定执行顺序（升序，同优先级按注册序），`tags` 还用于冲突检测与诊断输出 |
| 槽位 | 全量 88 个 | 用户要求 |
| **装配** | 无参 `install_all` / `install_module(_under)`（`inventory` 收集）与显式 `install_hooks(decls, selector)` 并存 | 应用层一行装完；测试只装自己声明的，互不污染 |
| **模块名** | 属性**必填** `module = "audit::smtp"` | `module_path!()` 跨环境不一致，不可控 |
| **子集装配** | `::` 分隔 + `module_under(prefix)` | 边界由 `::` 保证，`audit` 不匹配 `auditx` |
| **测试隔离** | `TestApp::new()` / `Fixture::new()`（除 recorder 外无绑定）+ 按需装 | 404 场景共用二进制不互污染 |
| **路由声明** | `#[route]` 单点 + `#[controller]` 分组 | 与 hook 同为属性宏，共用 `module` |
| **controller** | **纯分组**，无 `&self`、无实例 | 依赖从 `ctx.app()` 取，与 PB 一致 |
