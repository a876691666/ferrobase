# Spec — Rust 代码块运行时高亮

**相关**：[ADR 0011](../adr/0011-runtime-rust-highlight.md)、[站点文档风格规约](../agents/doc-style.md)
**状态**：ready-for-agent

## Problem Statement

文档站里 290 个代码块全是单色。其中 58 个是 Rust —— `#[hook]` 声明、`Plugin` 实现、
`Selector` 组装 —— 而这套文档最有说服力的部分恰恰就是这些片段。读者在一屏里要区分
「哪部分是宏、哪部分是字符串、哪部分是注释」，目前只能靠逐字读。

`site.css` 早就写好了 `pre .c / .p / .s / .k` 四个 token 样式，但没有任何东西生成这些
span，所以这份设计意图一直是空的。

## Solution

在浏览器里用 Prism（core + Rust grammar）高亮**显式标记为 Rust** 的代码块。
内容文件只负责声明"这段是 Rust"，渲染层负责上色；其余 232 个代码块（curl、JSON、
HTTP、SQL）保持现状。

## User Stories

1. 作为读 Rust 扩展文档的开发者，我想让 `#[hook]`、`fn`、`impl` 与注释有区分，这样我能扫一眼看出结构而不是逐字读。
2. 作为读 Rust 扩展文档的开发者，我想字符串和宏调用有不同颜色，这样我能分清模板文本和代码。
3. 作为读文档的人，我想非 Rust 的示例（curl、JSON）保持原样，这样它们不会因为错误的词法规则变得花花绿绿。
4. 作为站点维护者，我想语言由内容文件显式声明，这样高亮不会随时间漂移成"看起来差不多"。
5. 作为站点维护者，我想漏标 Rust 块的时候有机器检查报出来，而不是靠人翻页发现没上色。
6. 作为站点维护者，我想高亮不引入构建期依赖，这样 `site:build` 的产物仍然只是 HTML + 静态 assets。
7. 作为站点维护者，我想引擎的字节数是有记录的，这样将来加语言或换引擎时知道起点在哪。
8. 作为移动端读者，我想长代码行仍然横向滚动而不是换行，这样 Rust 的链式调用不会被打散。
9. 作为深色模式用户，我想高亮配色跟随现有主题变量，这样不用维护第二套颜色。
10. 作为读文档的人，我想高亮不改变代码文本本身（复制出来仍是原始代码），这样我可以直接粘贴。

## Implementation Decisions

- **引擎**：Prism，只有 `core` 与 `rust` 两个模块，作为静态文件放在 `website/static/assets/`。
  不引 `prismjs` 为构建依赖——直接把两个 min 文件放进 assets，与现有
  `search-index.js` / `app.js` 的形态一致。
- **加载**：`website/src/app.html` 里在现有两个 `<script>` 之后各加一个。全站加载是 ADR 0011 D3
  的明确选择，接受"非 Rust 页面多下 4.2 KB"的代价。
- **语言声明**：内容文件用 `<pre><code class="language-rust">`。这是 Prism 的原生约定，
  不需要额外适配层。当前 290 个 `<pre>`、6656 个 `<code>` 都没有属性，所以不冲突。
- **调用面**：`app.js` 里新增一段，调用 `Prism.highlightAllUnder(document)`。不按页判断、
  不按块遍历——Prism 自己会跳过没有 `language-*` 的块。
- **降级**：`Prism` 不存在时（脚本被拦、CSP、旧浏览器）静默跳过。代码块保持单色，
  功能不受影响。
- **配色**：复用 `site.css` 已有的 `pre .c / .p / .s / .k`，只用现有主题变量。
  需要补的 token 类别在实现时按 Prism 的 class 名对齐（`token.keyword` 等），
  不新增颜色值。
- **不改内容语义**：只在 `<code>` 上加 class，不动代码文本一个字节。

## Testing Decisions

好的测试测**外部行为**：给定一段标记过的 HTML，高亮之后 DOM 里出现了 token span，
且代码文本内容不变。

- **声明完整性（lint）**：新增一条检查——某个代码块若在 `rust-*` 页面且内容呈现 Rust 特征
  （`fn `/`impl `/`#[`/`use ferrobase` 等 ≥2 个），却没有 `language-rust`，报错。
  这条是防止"新写的 Rust 示例忘了标"的唯一机器保障。
- **不误报**：同一检查必须对 curl、JSON、HTTP 块保持沉默，用现有语料验证
  （应当只有 58 个块被要求标记）。
- **渲染行为（浏览器）**：用 Playwright 打开一个已标注页面，断言
  - `.language-rust` 块内出现 `span.token`；
  - `textContent` 与高亮前一致（不丢字符、不改空白）；
  - 非 `language-rust` 块内**没有** `span.token`。
- **降级**：阻断 prism 脚本后，块内容仍是完整代码文本。
- 现有 `site:test` / `site:lint` / `site:build` 必须继续全绿。

## Out of Scope

- `bash` / `json` / `http` / `sql` 的高亮（ADR 0011 D4）。
- 行号、复制按钮、行高亮、diff 视图。
- 构建时高亮（ADR 0011 D1 已否决，作为将来的性能选项保留）。
- 改动任何代码示例的内容本身。

## Further Notes

ADR 0011 记录了被否决的替代方案与真实代价数字（Prism core+rust = raw 9.9 KB /
gzip 4.2 KB，比现有整个 `app.js` 的 gzip 3.1 KB 还大）。若将来首屏预算吃紧，
第一个该改的就是 D3 的"全站加载"，改动点集中在 `app.html` 一行与 `prepare.mjs` 的一次扫描。
