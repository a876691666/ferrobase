# 站点文档风格规约（据同类项目实测）

> 这份文件是本仓库站点文档的写作基准。任何新增或重写 `website/src/lib/content/*.html`
> 的改动都应先读它。它由实测抓取同类项目（PocketBase、axum、Hasura）得出，不是凭感觉定的。
> 度量口径与验收脚本见文末。

## 参照对象与实际观察

| 参照 | 观察到的结构 | 口吻特征 |
|---|---|---|
| **PocketBase** `go-event-hooks`（本站明确对标的站点） | 一句话定义 → 3 条要点列表 → 之后**每个 hook 就是「一段说明 + 一个最小片段」**，一路到底 | 第二人称、祈使句、单段 15–25 词；类型细节一律外链 pkg.go.dev，正文不写字段表 |
| **PocketBase** `go-routing` | 一段引言（建在什么之上、从哪拿入口）→ **立刻一个完整示例** → 紧凑方法清单 → 示例注册出的端点列表 | 先给能跑的东西，再解释；不铺概念 |
| **axum** crate 文档 | 一行定位 → High-level features 五条 → 每个概念一节、每节示例先行；页面底部是自动生成的 API 索引 | 正文只讲「为什么/怎么用」，**结构体字段表交给 API reference**，正文不重复 |

共同点，也是我们要照搬的三条：

1. **示例在前，解释在后。**
2. **正文不写类型形状表**——字段清单属于 API reference，正文链接过去。
3. **一段一个意思，句子短。**

## 本站实测出的问题（同口径量化）

| 页面 | 最长段落 | 平均段落 | >100 词段落 | alert 框 |
|---|---|---|---|---|
| `rust-event-hooks` | **235 词** | 64 | 4 | 9 |
| `rust-routing` | 203 词 | 52 | 3 | 3 |
| `use-as-framework` | 201 词 | 55 | 2 | 0 |
| `rust-overview` | 178 词 | 54 | 3 | 3 |

参照对象平均段落 15–25 词。**我们的段落是它们的 2–4 倍长。**

`rust-event-hooks.html` 的具体病灶：读者看到第一行代码之前，先读了约 **500 词散文**
——235 词的 lede（十句里塞了声明方式、Selector、注册表语义、优先级、链终点、生命周期槽、ABI 版本
七件事）+ 一个 250 词的 "Status: ABI v3 ..." alert。后者是**发版说明**，被放在了「这是什么」
的位置上。PocketBase 对应页是：一句话定义 + 三条要点，然后直接进第一个 hook。

## 硬规则（写作时必须遵守）

1. **首屏回答「怎么做」。** 页面开头最多两句定位 + **一个可运行示例**。
   发版说明、ABI 版本、迁移史一律移到页尾 `## Status and compatibility`，或单独成页。
2. **一段一个意思，≤ 40 词。** 超过 60 词必须拆段；超过 100 词基本可以判定没拆。
3. **每节结构固定**：≤3 句引子 → 一个完整示例 → （可选）一条注意事项。不要第四段。
4. **正文不写字段表 / 类型表。** 需要列字段时，一句话描述 + 指向 API 文档。
   现有的 `<table>` 若在罗列类型形状，删掉或压成一行。
5. **alert 只用于真正的警告或坑**，每页 ≤2 个。状态、历史、"看起来像但其实是" 都不该用 alert。
6. **第二人称 + 祈使句。** 写 "Put `#[hook]` on the impl"，不写 "The attribute is placed on the impl by the user"。
7. **先命名再解释机制。** 读者知道这东西叫什么、干什么之前，不要先讲它内部怎么实现。
8. **保留全部事实**。这次是重排与压缩，不是删信息：每个技术细节都要么留在正文，
   要么明确移到页尾某节，不允许凭空消失。

## 改写示例（来自本站真实文本）

**改前**（235 词单段，七件事混在一起）：

> Hooks are declared next to their handler. Put `#[hook(...)]` on an `impl Hook<Event>`
> block, write `async fn call(...)`, and keep state in `self`. Declarations are assembled
> by module with `Selector`; underneath they are the typed, ordered registry: handlers run
> by ascending priority, the first error stops the chain, and the default logic is the
> chain's terminal element — call `ctx.next().await?` or return without it to skip the
> default. The three lifecycle slots stay synchronous `Hook<E>`; every other slot is an
> asynchronous `AsyncHook<E>`. The plugin ABI is version 3.

**改后**（两句 + 示例，其余下沉到对应小节）：

> Put `#[hook(...)]` on an `impl Hook<Event>` and write `async fn call(...)`. State lives
> in `self`; call `ctx.next().await` to run the default logic, or return without it to skip.
>
> ```rust
> ...一个完整示例...
> ```
>
> 链的执行顺序、错误传播、生命周期槽与 ABI 版本见下方对应小节。

**改前**（用 alert 装发版说明）：

> **Status: ABI v3 with 88 triggered hook kinds — every PocketBase runtime hook (RFC 0003).**
> ...250 words...

**改后**：移到页尾 `## Status and compatibility`，正文首屏只留一句
"Every PocketBase runtime hook is available (88 kinds, ABI v3) — see Status."

## 验收口径

- 首屏（第一个 `<pre>` 之前）正文 ≤ 120 词
- 全页没有任何 `<p>` 超过 100 词
- 每节都是「引子 → 示例 → 注意事项」的形状，没有连排三段以上的纯散文
- alert 数量 ≤ 2，且每一个都是真警告
- 技术事实零丢失：改写前后用 grep 对比关键 API 名与数字，数量不得减少

---

# 第二轮：更多 BaaS 站点（Hasura / Supabase / Appwrite / Parse 抓取结果）

## 新增参照：Hasura `Actions` 概览页

抓取 `hasura.io/docs/2.0/actions/overview/` 的实际结构：

1. **标题**
2. **一句话定义**（1 句）："Actions are a convenient and secure way to connect to REST APIs…"
3. **一句话用途**（1 句，列举场景）："Maybe you need to validate, process or enrich some data, call
   another API, or log a user in."
4. **一句话能力**（1 句）
5. **`Quick Links` 两条**：第一条永远是「Get started in 60 seconds」→ quickstart 子页；
   第二条「Learn how Actions work」→ 概念子页
6. 一张架构图
7. **`Using Actions`**：三张卡片，每张一句描述，各自链到子页

**首屏正文合计约 3 句 + 2 条链接。** 没有 API 表、没有版本史、没有 ABI 说明。

## 由此得到的结构性结论（比句子长短更重要）

所有成熟的 BaaS 文档都**按「任务」切页**，而不是一个主题一页到底：

| 站点 | 同一主题的页面切分 |
|---|---|
| Hasura Actions | Overview / Quickstart / Create / Action handlers / Permissions / Debugging / … |
| Supabase Database | Overview / Fundamentals / Basics / Intermediate / Access and security / … |
| PocketBase | 单页，但**每个条目只有一段 + 一个片段** |

我们的问题根因：**一个主题只有一页，所有深度都堆在同一页**。`rust-event-hooks` 曾 746 行、
`api-records` 曾 1014 行、`api-collections` 曾 963 行。句子改短只是缓解，切页才是解法。

> 2026-12-05 已切：`api-records` 678 + `api-records-auth` 300 + `api-records-batch` 92，
> `api-collections` 564 + `api-collections-config` 429，`rust-event-hooks` 415 +
> `rust-event-hooks-reference` 349（行数按 `wc -l`，与 `lineCount()` 同口径）。切分只搬小节、**heading id 一个都不改**，所以新页上的锚点名
> 与旧页一致；但**锚点所在的页面变了**——`/docs/api-records/#auth`、`/docs/api-collections/#import`
> 这类旧地址不会再命中，得改成新页地址。站内目前没有指向这些锚点的跨页链接（2026-12-05 已核），
> 所以这次没有加跳转桩；如果以后有外部链接进站，要在旧页放 `<div id="…">` 锚点桩。

## 本轮新增硬规则

9. **每个 `rust-*` / `api-*` 页开头加「at a glance」块**：一句话定义 → 一句话
   「什么时候会用到」→ 可选一条能力说明，**在第一个示例之前**。
   例外是**开头就已经把最短路径给出来**的页面：要么是一个能跑的完整示例（PocketBase 的做法），
   要么是一份完整索引（`faq` 的 `#questions` 就是这种）。这两种情况下再补引导只是噪音。
   `rust-overview`、`rust-event-hooks`、`rust-routing`、`rust-testing`（示例开头）与
   `faq`（索引开头）属于这一类——它们仍然要有定义句（它同时是 `lede`），但不要求
   「什么时候会用到」，也不要求 `Quick Links`。
   其余参考型页面（有很多节、没有唯一的第一件事）三件都要：`api-*`、`rust-collections`、
   `rust-migrations`、`rust-miscellaneous`、`how-to-use` 都在这一类。
   Quick Links 只有**一种形状**：`<p><strong>Quick Links</strong></p>` + `<ul>` +
   两条 `<li><a href="#…">…</a> &mdash; 注解</li>`。行内
   `<strong>Quick Links:</strong> a &middot; b` 变体和用 `<h2>` 当标题的写法都已废弃
   （前者读起来像正文，后者会让自己出现在「On this page」目录里）。
10. **首屏不允许出现**：版本号、ABI、迁移史、"已落地/未落地"清单、字段表。
    这些一律放页尾 `## Status`、`## Limits` 或子页。
11. **超过 700 行的页必须评估切分**：把「概念」「任务」「参考」拆成 Overview + 子页，
    Overview 只保留 at-a-glance + 卡片网格 + Quick Links。切页要加一条 `pages.json`
    条目（`slug` / `title` / `description` / `breadcrumb` / `name`）并在 `site.js` 的
    侧栏数组里加一行；`pages.js` 不再需要手改——它由 `pages.json` + `import.meta.glob` 派生。
12. **API 参考页的 alert 上限是 2**。超过这个数的页面多半是把「注意」当成段落用：
    真警告才留 alert，其余写成正文或 `## Limits` 条目。上限由机器检查，本文不记数——
    数会随页面改动过期，见下节「哪些规则已经有机器检查」的 `alert ≤2（rule 5/12）` 一行，
    跑 `npm run site:lint` 即知现状。
13. **进抽屉的章节必须是“条目集合”。** `site.js` 的 `drawerSections` 把页面上的某些章节
    折成抽屉：该节下面要有 2 个以上各自带标题、能独立阅读的条目（端点、方法簇、hook 类别、
    设置键组、字段类型组）。**单张表或单段解释不折**——没有可分的条目，折了只是把唯一的内容
    藏起来；表格不是判据，能不能按条目找才是。标题要能独立说明这一段，不要把半句话、例子的一半、
    或依赖上一段的续写放进抽屉。
    改标题 id 会让白名单指向不存在的锚点，`npm run site:test` 会红；新增重页要同时加一行
    白名单，见 [ADR 0010](../adr/0010-docs-outline-and-drawers.md)。

## 哪些规则已经有机器检查

规则只写在文档里就会腐烂。下面这些由 `npm run site:lint` 执行（只读，秒级），
`npm run site:test` 覆盖抽取与切分逻辑本身；CI 的 `website` job 两个都跑。

| 规则 | 检查什么 | 失败方式 |
|---|---|---|
| 锚点完整 | 每个 `href="#…"` 都能在本页找到同名 id | error |
| id 唯一 | 同一个 id 不出现两次 | error |
| 一个页面一个标题 | 多于一个 `<h1>` | error |
| rule 10 | 第一屏（到第一个 `<pre>` 为止）出现 `v1.2.3` / `1.2.3` | error |
| 首屏 ≤120 词 | 到第一个 `<pre>` 为止 | error |
| 一段 ≤100 词（rule 2） | 最长的 `<p>` | error |
| alert ≤2（rule 5/12） | `<div class="alert alert-">` 的个数 | error |
| rule 9 Quick Links | canonical 形状、恰好两条、每条带 `&mdash;`、指向一个锚点（可以是别的页） | error |
| 标题必须可链接 | `<h2>`–`<h6>` 缺 `id`（`<h1>` 除外：标题不是锚点） | error |
| 死页 | 内容目录里的 `.html` 没有出现在 `pages.json` | error |
| rule 11 | 页面超过 700 行 | **warning**（规则要求"评估切分"，不是"必须切"，所以不阻断） |

没有机器检查、只能靠人眼的：rule 1/6/7（示例在前、第二人称、先命名再解释）、
rule 8（保留全部事实）、rule 3/4（每节结构、正文不写字段表），以及 rule 9 里
"第一条是最短上手路径"这类判断。

## 站点实测待办（2026-12-05，同口径）

首屏词数 / 最长段落 / alert 框：

> **口径修正（2026-12-05）**：早期统计用 `<div class="alert` 作 alert 计数，这个正则会
> 同时匹配 `<div class="alert-body">`，把每个 alert **框算成 2 个**。正确口径是
> `<div class="alert alert-`。下表 alert 列已按正确口径重算，首屏/最长段不受影响。

| 页面 | 首屏 | 最长段 | alert（真实框数） |
|---|---|---|---|
| `collections` | **1248** | 104 | 1 |
| `faq` | **870** | 71 | 0 |
| `authentication` | **548** | 100 | 1 |
| `rust-console` | **497** | 75 | 1 |
| `intro` | **400** | 62 | 1 |
| `rust-record-proxy` | 375 | 82 | 1 |
| `api-records` | 327 | 127 | 3 |
| `api-collections` | 265 | 129 | 5 |
| `api-rules-and-filters` | 257 | 127 | 2 |
| `rust-record-operations` | 243 | 108 | 1 |

当时全站 39 页里，**17 页首屏 >120 词**、**17 页仍有 >100 词段落**——这是 2026-12-05
切页与压缩**之前**的口径快照，不是现状。
（当时 `api-collections` 的 5 个框是全站最多的，超过第 12 条的上限 2。）

---

# 度量与验收

三条硬指标，任何一次站点改动都可以用同一口径复核：

| 指标 | 口径 | 上限 |
|---|---|---|
| 首屏词数 | 从页面开头到第一个 `<pre>` 之间的可见文本词数（去标签） | ≤120 |
| 最长段落 | 所有 `<p>` 里最多的那个词数 | ≤100（目标 ≤40） |
| alert 框 | `<div class="alert alert-` 的出现次数（`alert-body`/`alert-icon` 是内部标记，不算） | ≤2 |

复核脚本（在仓库根目录跑）：

```bash
python3 - <<'PY'
import glob, re, os
bad=[]
for f in sorted(glob.glob('website/src/lib/content/*.html')):
    s=open(f).read()
    i=s.find('<pre>')
    head=re.sub(r'<[^>]+>',' ', s[:i if i>0 else len(s)])
    first=len(re.findall(r'[A-Za-z]{2,}', head))
    paras=[len(re.findall(r'[A-Za-z]{2,}', re.sub(r'<[^>]+>',' ',p)))
           for p in re.findall(r'<p\b[^>]*>(.*?)</p>', s, re.S)]
    longest=max(paras) if paras else 0
    boxes=len(re.findall(r'<div class="alert alert-', s))
    if first>120 or longest>100 or boxes>2:
        bad.append((first, longest, boxes, os.path.basename(f)[:-5]))
print(f'{len(bad)} 页超标', bad)
PY
```

2026-12-05 收尾时为 **39 页，超标 0 页**。

2026-12-05 复核（站点当前状态）：**41 个文档页**（`pages.json` 条目数；
内容目录共 43 个 `.html`，`landing` / `not-found` 是站点壳页，不属文档页），**超标 0 页**。

# 改写时的零丢失要求

压缩 ≠ 删信息。每页改写前后都要做一次清单对比，任何一个不得减少：

- 代码块里的标识符（API 名、字段名、flag）
- 数字（端口、状态码、上限、超时）
- endpoint 路径与 HTTP 方法
- 错误码
- 已有锚点 id（页面内链接会断）

做过的对比方式：提取前后两版的全部 `code` 文本与数字做集合/计数 diff，LOST 必须为空。
