## 核心类型

```text
/// handler 的统一签名：ctx 首参，返回 Result<()>
///
/// 用户实现时照旧写 `async fn call(...)`（编译器自动转换）；
/// trait 一侧写成 RPITIT，是因为 MSRV 1.89 下 `async fn` in trait
/// 无法附加 `+ Send` 约束，而 hook 必须能跨线程被调度。
pub trait Hook<E>: Send + Sync {
    fn call(&self, ctx: &mut Ctx<'_, E>) -> impl Future<Output = Result<(), Error>> + Send;
}

/// 环绕型 handler：输出不是 Result<()>，而是下游的返回值。
///
/// 注意：目前没有任何槽位声明这个 trait（见「环绕型中间件」一节），
/// HTTP 请求的环绕中间件走 `#[middleware]`。
pub trait Middleware<E>: Send + Sync {
    type Output;
    fn call(&self, ctx: &mut Ctx<'_, E>) -> impl Future<Output = Self::Output> + Send;
}

/// 事件 + 基建的统一门面
pub struct Ctx<'a, E> {
    event: &'a mut E,
    /// 构造时升级一次，避免每次 `app()` 重升级，也让一次调用内答案稳定。
    app: Option<Arc<App>>,
    /// 哪条声明绑定了这个 handler：`logger()` 靠它标注 module/slot/handler。
    origin: HookOrigin,
}

/// 绑定该 handler 的声明。手搓的 `Ctx` 停在 `HookOrigin::UNKNOWN`（三个字段都是 `-`）。
///
/// `slot` 不能省：一个 `impl` 可以堆叠多个 `#[hook]`，此时 `handler` 三者相同，
/// 只有 `slot` 能把三条绑定在日志里区分开。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HookOrigin {
    pub module: &'static str,
    /// 槽位的 snake_case 名，如 `"record_create_success"`。
    pub slot: &'static str,
    pub handler: &'static str,
}

impl Default for HookOrigin {
    /// 手写而非 derive：derive 会给 `("", "", "")`，而 `UNKNOWN` 是 `("-", "-", "-")`，
    /// 两者并存意味着日志里有时是空串有时是 `-`。
    fn default() -> Self { Self::UNKNOWN }
}

/// `Ctx` 作用域内的 logger：转发 `tracing` 并自动附上 module/slot/handler 字段。
#[derive(Debug, Clone, Copy)]
pub struct HookLogger { origin: HookOrigin }
```

**为什么 `Ctx` 只有三个字段。** 早先这一节还画过一个「handler 是否已驱动下游」的三态枚举
（`Drove` / `Pending` / `Stopped`）连同 `Ctx` 上的对应字段，它已经删掉了：
本文件自己的决策（见「决策摘要」里的 *链驱动 = handler 显式 `next()`* 与「已知取舍」）
都写明链由 handler 显式驱动，而三态里的 `Pending` 分支恰恰要求引擎在 handler 返回后
替它跑完后半条链 —— 两者不能同时成立。实现只保留了显式驱动那条，字段随之消失。
今天 `Ctx` 就是 `{ event, app, origin }`：事件的借用、可选 app 句柄、声明来源。

### 真实方法表

```text
impl<'a, E> Ctx<'a, E> {
    /// 直接给一个 app 句柄（触发路径已持有 Arc<App> 时用）。
    pub fn with_app(event: &'a mut E, app: Option<Arc<App>>) -> Self;
    pub fn event(&self) -> &E;
    pub fn event_mut(&mut self) -> &mut E;
}

impl<E> Ctx<'_, E> {
    /// 事件不带 app 时返回 `Error::Hook`，不 panic。
    pub fn app(&self) -> Result<Arc<App>, Error>;
    /// 配置快照，`Arc<Settings>`，跨 await 持有免费。
    pub fn settings(&self) -> Result<SharedSettings, Error>;
    /// 只问有没有 app，不升级。
    #[must_use]
    pub fn has_app(&self) -> bool;
    /// 事件不带 app 时返回 `Error::Hook`。
    pub fn db(&self) -> Result<&ferrobase_db::Database, Error>;
    /// 永不失败；没有 origin 时字段是 `-`。
    #[must_use]
    pub fn logger(&self) -> HookLogger;
    #[must_use]
    pub fn origin(&self) -> HookOrigin;
}

impl<'a, E: AppAccess> Ctx<'a, E> {
    /// 从事件自身取 app（事件带弱句柄），生成的 binder 走的是下面这个。
    pub fn new(event: &'a mut E) -> Self;
    /// 生成代码用它，日志里才有 module / slot / handler。
    pub fn with_origin(
        event: &'a mut E,
        module: &'static str,
        slot: &'static str,
        handler: &'static str,
    ) -> Self;
}

impl<E: ChainEvent> Ctx<'_, E> {
    /// PocketBase 的 `e.Next()`；返回 boxed future，所以 `ctx.next().await` 得 `Result<()>`。
    /// 第二次调用是文档化的 no-op（`ChainEvent` 自己保证只驱动一次）。
    pub fn next(&mut self) -> BoxHookFuture<'_>;
}

impl HookLogger {
    pub fn origin(&self) -> HookOrigin;
    pub fn info(&self, message: impl std::fmt::Display);
    pub fn warn(&self, message: impl std::fmt::Display);
    pub fn error(&self, message: impl std::fmt::Display);
    pub fn debug(&self, message: impl std::fmt::Display);
}
```

| 想做的事 | 写法 | 备注 |
|---|---|---|
| 读事件 | `ctx.event()` | 事件字段是 `pub` 的（如 `event.record`） |
| 改事件 | `ctx.event_mut()` | **只有持久化前触发的槽位会落库**（如 `RecordCreate`）；`*Success` 槽在写库之后触发，改字段不会进库，也不会进响应 |
| 拿 app | `ctx.app()?` | 没有句柄是 `Error::Hook`，不是 panic |
| 只判断有没有 app | `ctx.has_app()` | 静默停止分支：`if !ctx.has_app() { return Ok(()); }` |
| 查库 | `ctx.db()?` 后接 `.with_write(..)` / `.with_conn(..)` | 返回 `&Database`，SQL 在闭包里跑 |
| 记日志 | `ctx.logger().info(..)` | 四级齐全，自动带 `module` / `slot` / `handler` |
| 读配置 | `ctx.settings()?` | `Arc<Settings>` 快照 |
| 驱动链 | `ctx.next().await` | 只驱动一次；重复调用是 no-op |
