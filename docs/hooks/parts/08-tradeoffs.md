## 迁移策略

1. 新 trait / Ctx / 属性宏先落地，旧 API 不动
2. 语料按 wave 迁移：每 wave 一类形态（无状态 → channel → Mutex → 环绕）
3. 每 wave 跑 `cargo test -p pb-corpus`，绿了再下一批

迁移结果：`hook!` 在语料里的调用数归零；记录类 handler 以 `#[hook]` 为主，例外是几个仍直接用
`bind`/`bind_tagged` 的观察/快照闭包（如 `record_hooks/mod.rs` 的 create 观察者），以及
`decl-001` 刻意保留的 legacy `#[on_record_create]` 对照。

## 已知取舍

| 取舍 | 说明 |
|---|---|
| `&self` 强制 `Mutex` | channel 可消掉大部分 |
| 不提供「自动驱动」开关 | 链驱动只有显式 `next()`；环绕型必需，统一优先 |
| `ctx: &mut Ctx<'_, E>` 有两处标点 | `'_, E` 无法避免：`Ctx` 借的是 `&mut E`，事件类型是泛型参数 |
| 每个 handler 需要 `impl` 块 | 用户明确接受样板成本 |
| `build` 与 `default` 互斥 | 一个声明只有一种构造方式，避免两条装配路径互相矛盾 |
| 无参装配看全二进制 | 同一测试二进制里的其他声明也会被 `install_all` 收进来，所以测试用显式入口 |
| `Ctx` 不带派生操作符 | `db()` 是 `Result<&Database>`（app 句柄可选），查询要进 `.with_write` 闭包 |