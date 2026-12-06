# Spec — 文档页侧边大纲与抽屉式章节

**状态**：已讨论定稿（2026-12-05），实现见 `.scratch/site-outline/issues/`
**相关**：[站点文档风格规约](../agents/doc-style.md)、[ADR 0010](../adr/0010-docs-outline-and-drawers.md)

## Problem Statement

文档页现在只有一块**内联**的 “On this page” 卡片，夹在 `<h1>` 与正文之间；它随正文
一起滚走，读长页时一旦离开首屏就再也看不到自己在哪一节。重页（`api-records` 678 行、
`authentication` 446 行、`rust-event-hooks` 415 行）即使有目录，读者仍要在几十个二级/三级
标题里持续滚动，找不到“这个页面上有哪些端点 / 哪些 hook 类别”。

另一边，PocketBase 的处理方式是把长页拆成**抽屉**：`api-records` 上 15 个端点、`go-event-hooks`
上 84 个 hook，每个都是「标题行常驻、点开才读正文」的折叠块。本站内容已经按节写好了，
但没有这一层折叠，所以参考型页面只能一路铺开。

## Solution

1. 文档页改为**右侧固定大纲栏**（Outline rail）：桌面端 sticky 在正文右侧，滚动时始终可见，
   当前阅读节高亮；窄屏收成正文顶部的一个可展开抽屉（原生 `<details>`，无 JS 也能用）。
   正文顶部那张内联卡片删除。
2. 重量页面在**渲染层**把白名单里的章节变成**抽屉**（`<details>`/`<summary>`）：进页全部收起，
   展开时把 URL hash 写成该节 id（PocketBase 的实际行为），标题行可带从节内请求示例推断出的
   HTTP 方法标签。`content/*.html` **一个字节都不改**。
3. 白名单是**页 + 章节锚点**的显式清单（`drawerSections`），只折**条目集合**：章节下
   有 2 个以上各自带标题、能独立阅读的条目（端点、方法簇、hook 类别、设置键组、字段类型组）；
   单张表或单段解释不折。

## User Stories

1. 作为读 `api-records` 的后端开发者，我想要右侧常驻的大纲，这样滚到第 400 行时还能直接跳到 “List and search”。
2. 作为第一次打开长页的读者，我想要页面先把章节标题列出来，这样我能一眼看出这页覆盖什么。
3. 作为查单个端点的读者，我想要把某个端点折起来只留标题行，这样相邻端点不会把当前端点挤出屏幕。
4. 作为对照 PocketBase 文档的读者，我想要抽屉的展开/收起与 PB 一致（默认全收起、点标题展开），这样两站行为不用重新学。
5. 作为分享锚点的作者，我想要展开抽屉时地址栏 hash 跟着变，这样复制出去的链接能回到同一节。
6. 作为从搜索结果进入的读者，我想要目标节在折叠状态时自动展开，这样点搜索结果不会落在一个收起的标题上。
7. 作为用键盘的读者，我想要 `<summary>` 原生支持 Enter/Space 展开，这样不用额外学快捷键。
8. 作为读 API 页的读者，我想要抽屉标题行显示 GET/POST 标签（能推断时），这样不用展开就能知道方法。
9. 作为读 hooks 参考的读者，我想要 hook 类别（Declaring / Assembly / Ctx …）折成抽屉，这样 415 行的页先给我 10 个类别。
10. 作为读 `authentication` 的读者，我想要 OAuth2、邮件流、token 这几个方法簇折起来，这样我能先看到有哪些认证路径。
11. 作为窄屏读者，我想要大纲变成一个 “On this page” 抽屉，这样它不占掉正文宽度。
12. 作为窄屏且无 JS 的读者，我想要大纲仍然能展开，这样静态页面不依赖脚本。
13. 作为读长页的读者，我想要大纲里高亮当前节，这样我知道自己读到哪。
14. 作为用浏览器查找（Ctrl+F）的读者，我想要抽屉里的文字仍被页面包含（不是懒加载），这样查找不会漏内容。
15. 作为内容作者，我想要抽屉完全由标题派生、配置只列锚点，这样我改正文时不会把折叠结构写坏。
16. 作为站点维护者，我想要白名单里写错锚点时测试直接失败，这样死配置不会悄悄上线。
17. 作为站点维护者，我想要折叠不改变 `content/*.html` 与 `pages.json`，这样现有的 12 条写作规则与度量口径全部继续成立。
18. 作为站点维护者，我想要大纲与抽屉在构建产物里可被 `site:build` 的链接检查覆盖，这样锚点断了会在 CI 里暴露。
19. 作为读短页的读者，我想要标题不足 4 个的页面不显示大纲，这样页面不因导航而变重。
20. 作为打印页面的读者，我想要打印时至少能看到抽屉标题行，这样打印结果仍有页面结构。

## Implementation Decisions

### 导航形态

- **右侧固定大纲栏**：桌面（>1080px）为正文右侧 200px 的 sticky 列，标题 “On this page”；
  只列 `h2`/`h3`，`h3` 缩进。条目数 < 4 时不渲染（沿用现有阈值）。
- **折叠节只列一级**：被折叠的节在大纲里只出现它自己的标题行；它内部的 `h3` 不进大纲
  （展开后也不进）。渲染时即可确定，不做 JS 重排。
- **滚动高亮**：IntersectionObserver 观察当前页的可见标题，高亮最近的一条；无 JS 时退化为静态列表。
- **窄屏（≤1080px）**：大纲变成正文顶部的一个原生 `<details>`（label “On this page”），
  桌面右栏隐藏；不引入覆盖层与焦点管理。
- **内联 TOC 删除**：`DocsArticle` 不再渲染 `.page-toc` 卡片，相关 CSS 一并移除。

### 抽屉

- 单位是**章节**：白名单锚点可以是 `h2`（一个端点/类别）或 `h3`（`#crud` 里被包住的
  `#update` / `#delete`）。一个 `h2` 与其内部的 `h3` 不允许同时进白名单。
- 渲染为 `<details class="drawer" data-anchor="<id>"><summary>原标题</summary>正文</details>`；
  **标题元素（含 id）原样放在 `summary` 内**，因此锚点、搜索索引、`headings()` 抽取全部不变。
  不新增、不改动任何 `content/*.html`。
- **默认全部收起**，不提供 Expand all / Collapse all（与 pocketbase.io 实测一致）。
- **展开写 hash**：`toggle` 事件里 `history.replaceState(null, '', '#' + id)`，与 PB
  `Accordion` 组件行为一致；收起不改 hash。
- **反向着陆**：页面加载或 `hashchange` 时，如果目标在未展开的抽屉内，先展开再滚动
  （搜索结果与外部锚点依赖这一条；PB 没有这条，但本站搜索索引是源文件派生的，不补会点到空节）。
- **方法标签**：从节内请求示例推断 HTTP 方法（`GET /api/...`、`curl -X PATCH`、
  无 `-X` 的 `curl .../api/...` 视为 GET、首个 `<pre>` 之前 `<code>METHOD</code>` 的提示句）。
  推断结果是**方法集合**：1 个或多个方法各渲染一个 pill；推断不出就不加。不做“这个节讲什么”的猜测。
- **打印**：浏览器不会打印关闭的 `<details>` 内容，这是已知限制；至少标题行会打印。
  不在本轮引入打印展开脚本。

### 白名单

- 配置形如 `drawerSections = { '<slug>': ['<anchor>', ...] }`，放在站点侧栏 taxonomy 同一处，
  不进内容文件。
- 判定问的是“折起来以后读者还能不能按条目找”，不是“正文里有没有 `<table>`”：`api-settings#keys`
  （9 个设置键组）、`api-collections#field-types` / `#collection-types`（表格但各带 `h3`）在
  白名单内；`#limits`、`#errors` 这种单表/单段不在。
- 这份名单来自 grill 阶段逐页选定：用户选的是“api 参考页 + 指南里的方法簇 + hooks/rust 重页”，
  所以 `#keys`、`#collection-types`、`#field-types` 在名单内。初稿把规则写成“不折参考表”，
  与选定名单冲突；按名单把规则修正为“条目集合”，并在 ADR D3 记录这次修正。
- 本轮纳入：`api-records`、`api-collections`、`api-collections-config`、`api-settings`、
  `api-records-auth`、`authentication`、`files-handling`、`rust-event-hooks`、`rust-testing`、
  `rust-routing`（具体锚点见工单）。
- 明确**不纳入**：`api-logs`、`api-rules-and-filters`、`collections` 等只有单节可折的长尾页；
  `rust-event-hooks-reference`（内容是大表参考，折起来只剩标题，收益为负）。
- 测试必须校验：slug 在 `pages.json` 里、锚点在该页存在、同一节不重复、父子锚点不同时出现。

### 布局与约束

- **保持 1140px 栅格**：正文列由 ~845px 收窄到 ~620px，右栏 200px；代码块已有横向滚动，
  接受这一代价，换取 header / landing 与现有视觉完全不动。
- 站点仍是 `csr = false` 的静态输出；不新增依赖、不新增构建步骤；客户端脚本只扩展现有
  `static/assets/app.js`（搜索、落地页 tabs、文档导航）。
- 组件 `<style>`（`OutlineRail`）会让 SvelteKit 产出
  `_app/immutable/assets/*.css` 并在预渲染 HTML 里引用；`tools/postbuild.mjs` 因此从
  “删掉整个 `_app`”改为“只删运行时、保留 `immutable/assets/`”。这是本次实现暴露的构建
  假设，不是新功能；`check-links.mjs` 会因缺失的 CSS 链接失败，`site:build` 即验证。
- 抽屉用原生 `<details>`，折叠本身不需要 JS；JS 只负责 hash 同步、反向着陆与滚动高亮。
- 搜索索引（`tools/prepare.mjs`）继续从标题派生，不感知抽屉；它指向的节由反向着陆打开。

## Testing Decisions

- **最高缝**：`website/src/lib/toc.js` 这个纯模块（既有缝，`node` 直接 import，不构建、不写盘）。
  新增的切段、方法推断、大纲派生、白名单校验都放这里，`tools/site/test-toc.mjs` 覆盖。
- **组件缝**：沿用现有“读组件源码断言结构”的做法（已有测试就是这样锁 `DocsArticle` 的渲染顺序），
  新增大纲组件的结构断言；不新增 Svelte 测试运行时。
- **构建缝**：`npm run site:build`（含 `check-links.mjs`）在集成门里跑，验证产物里的锚点、
  404、sitemap，并**机器校验白名单**：每个 `drawerSections` 锚点在对应页面的产物里必须有一条
  `<details class="drawer" data-anchor="…">`，且不允许多出未列入白名单的抽屉、不允许内联
  `.page-toc` 卡片回来。
- 测试只断言外部可观察行为：给定 HTML 与白名单，得到哪些块、哪些方法标签、哪些大纲条目；
  不断言内部实现细节（正则写法、函数拆分）。
- 反例必须能红：白名单写错锚点、父子同折、method 推断误判，都要有 fixture 级别的失败用例。

## Out of Scope

- 不改写任何 `content/*.html`、`pages.json`、`pages.js`；
- 不改左侧主导航的信息架构（分类、层级、展开逻辑）；
- 不做跨页大纲、上一页/下一页改版、阅读进度条、回到顶部按钮；
- 不做打印时自动展开；
- 不做移动端覆盖式抽屉与焦点陷阱；
- 不引入搜索服务（Pagefind/Algolia）或新的前端框架。

## Further Notes

- PocketBase 的实现证据（2026-12-05 抓取）：`/docs/api-records/` 15 个
  `accordion-content hidden`、无展开全部按钮；`/docs/go-event-hooks/` 84 个折叠项；
  其 `Accordion` 组件在展开时 `history.replaceState(..., '#'+id)` 并 `scrollIntoView`。
- 站点现有的 12 条写作规则与三条度量（首屏 ≤120 词、段落 ≤100 词、alert ≤2）都从**源文件**
  计算，抽屉不改变这些数字——这也是坚持“渲染层派生、内容零改动”的理由之一。