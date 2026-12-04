# Hook 声明式绑定 — 最终方案

这份文档按章节拆成了 `parts/` 下的多个文件，因为**它的代码块是 doctest**：
`crates/ferrobase-api/src/hook_design/` 用 `#![doc = include_str!(...)]`
把每个部件引入为一个隐藏模块，于是 `cargo test -p ferrobase-api --doc`
会编译文档里的每一个 `rust` 块。设计承诺一旦编译不过，测试就红。

拆分的另一个原因是可并行维护：每个部件是一个独立文件，
可以由不同的人/代理同时改而不互相冲突。

请按顺序阅读：

| 顺序 | 文件 | 内容 |
|---|---|---|
| 1 | `parts/00-intro.md` | 标题与决策摘要 |
| 2 | `parts/01-core-types.md` | 核心类型与真实方法表 |
| 3 | `parts/02-writing-styles.md` | 用户态五种写法 |
| 4 | `parts/03-middleware-config-slots.md` | 环绕型中间件、`build =`、多槽堆叠 |
| 5 | `parts/04-metadata-and-selector.md` | 模块名、命名、参数、装配入口、`Selector` |
| 6 | `parts/05-assembly-and-report.md` | 声明与收集、`AppInstallExt`、`InstallReport`、诊断 |
| 7 | `parts/06-testing.md` | 测试形态 |
| 8 | `parts/07-routes-and-api.md` | 路由属性宏与现有 API 的关系 |
| 9 | `parts/08-tradeoffs.md` | 迁移策略与已知取舍 |

## 代码块的两条约定

- **可运行示例**：完整程序，读者不需要看的 setup 用 `# ` 隐藏行，必须编译通过。
- **签名草图**：只有签名没有函数体（`;` 结尾）的块不是程序，围栏写成 `text`。
  它的准确性由 `crates/ferrobase-api/tests/design_surface.rs` 断言真实声明来保证。
