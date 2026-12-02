# RFC 0005 — Closing the `html/template` contextual-analysis residual

- **Status:** **Implemented through PARSER-P3W** (2026-12-02, `feat/p3w`).
  P0, P1, P2, P3E and P3W are landed in `crates/ferrobase-template`; **P4
  (named-template specialization) is the only open phase** and owns the three
  remaining strict-corpus gaps (`template/call-attr`, `template/call-text`,
  `template/call-text-context`). The H1/H2 decision is taken: **H2** is
  implemented (`Value::Html` follows Go's content types) and **H1 was rejected
  because it leaves G19 open** (§3.6).
- **Baseline:** Ferrobase merged tree `392fddd`, worktree `/tmp/fb-p3w` (branch
  `feat/p3w`). Go reference: `go1.26.4`
  (`/opt/homebrew/Cellar/go/1.26.4/libexec/src/html/template`), the same
  standard-library version the parity notes and the 196-case corpus were
  generated against.
- **Related:** [RFC 0004](0004-extension-surfaces.md) (template/extension
  surfaces; now records the engine as landed),
  [`../PARITY_STATUS.md`](../PARITY_STATUS.md) (verification gates),
  [`../REMAINING_ALIGNMENT.md`](../REMAINING_ALIGNMENT.md).
- **Scope:** design record and landing report. P0–P3E/P3W are implemented in
  `crates/ferrobase-template`; P4 remains. Appendix A keeps the historical
  pre-port differential probe; Appendix D reports the post-P3W strict-corpus
  result and the residual list.

## 1. Summary and recommendation

Go's `html/template` is **not** a runtime escaper that inspects the surrounding
text as it writes. It is a **one-time whole-tree rewrite**: it walks every
template node with a `context` tuple, folds branches and callees into a static
context, **rewrites literal text** (escaping `<`, deleting comments, defanging
`<!--`/`<script`/`</script` inside JS literals) and **rewrites action
pipelines** by appending escaper functions. Ferrobase does none of the static
part: it keeps one mutable `HtmlState` during rendering and chooses an escaper
after the value has already been evaluated. That architectural difference — not
"missing a JS/CSS parser" — produces almost every observable divergence.

Measured before the port: **20 gap classes**, of which **six** (literal `<`,
comment removal, end-context validation, branch joins, predefined-escaper
rules, template-call context specialization) are strictly unreachable from a
write-time state machine. Two were directly injection-relevant (`attr`-name
filtering and `meta content="…url=…"`); the rest were wrong-but-safe bytes or
validation. P3E/P3W closed every class except the template-call specialization
(G7), which is P4's three corpus rows.

Decision (taken on this evidence):

1. **Option A landed** (port the context/transition/escape machinery and
   rewrite at load time). It **replaced** the ad-hoc runtime tracker instead of
   layering on it: `render.rs` went from 2,704 lines before the wiring to 659
   lines now, and the engine lives in `context.rs`, `transition.rs`,
   `escapers.rs` and `escape.rs`. The storage shape is **A2** (internal mirror
   IR, §3.2), not the A1 public-AST change the RFC recommended, because adding
   a field to the public `Node::Action` would be a breaking change.
2. **P0–P3E/P3W are done; P4 is open.** The strict corpus is **196 cases = 193
   pass + 3 P4 gaps**, and every non-P4 gap is closed (Appendix D).
3. **H2 is implemented** for `Value::Html`: the escapers inspect the value's
   content type, so safe HTML is not tag-stripped in text/RCDATA, tag-stripped in
   attributes and URL-filtered/JS-escaped elsewhere. **H1 (verbatim
   pass-through in every context) was rejected**: it keeps G19 open by
   definition and would leave `Value::Html` in a URL/JS context unfiltered
   (§3.6).
4. **Risk to the 537-case oracle stayed effectively zero**: no production code
   constructs `TemplateKind::Html` (the mail layout is `Text`), the oracle
   compares HTTP/JSON and never rendered HTML (Appendix B), and the gated
   `Text`-kind fixtures are byte-identical. The P3W run reported 537/537; the
   final combined gate on the merged tree `392fddd` confirmed **537/537 on both
   runs** with clean clippy/fmt (see `PARITY_STATUS.md`).
5. **Option B** (incremental runtime fixes) is now moot: it was the stopgap
   while A was deferred, and A is implemented.
6. **Option C** (embed a real JS/CSS tokenizer) remains **rejected**: Go itself
   has no full JS/CSS parser, so parity means reproducing Go's approximations.

### Landing status (2026-12-02, `18034a4`)

| Phase | Status | Where |
|---|---|---|
| P0 — measurement harness | ✅ done | `tools/context-vectors/` (Go generator + 196-case `corpus.json`) and `crates/ferrobase-template/tests/context_vectors.rs` (strict mode under `CONTEXT_VECTORS_STRICT=1`) |
| P1 — context + transition | ✅ done | `src/context.rs`, `src/transition.rs` (Go `context.go`/`transition.go` ports) |
| P2 — escapers and tables | ✅ done | `src/escapers.rs` (Go `html`/`js`/`css`/`url`/`attr`/`content` ports, `attr_type` table) |
| P3E — escape engine | ✅ done | `src/escape.rs` (load-time whole-tree rewrite, text rewrite, escaper chain selection, `join`/`nudge`) |
| P3W — wiring | ✅ done | `src/registry.rs` runs the pass for `Html` and stores the plan/deferred error; `src/render.rs` executes the escaped tree; runtime `HtmlState`/`JsState`/`CssState`/`html_action_text` tracker deleted; `TemplateError::Escape` + `EscapeCode` |
| P4 — callee specialization | ⛔ open | `mangle`/derivation fixed point; the 3 remaining corpus rows; a reachable `{{template}}` returns `ErrOutputContext` with a "requires P4" message |
| P5 — hardening/docs | 🟡 partial | Docs updated in this pass; the hand-rolled property/idempotence tests described below were **not** added, so P5 is not claimed complete |

Current template package: **154 tests** = 84 lib + 66 `tests/rendering.rs` + 2
`tests/context_vectors.rs` + 2 doctests. Strict corpus: **196 cases, 193 pass,
3 expected P4 gaps, 0 fail**.

## 2. The residual, measured

### 2.1 How Ferrobase rendered an HTML-kind template before P3W (historical)

This subsection records the pre-port shape that produced the measured gaps; the
runtime tracker described here **no longer exists** (P3W deleted it, §5).

Entry: `registry.rs:189-205` (`load_string_with_kind`) parses once and stores
`Parsed`; `registry.rs:369-385` (`make`) wraps it in `RendererInner`; the parse
error is *deferred* and surfaces from `render` (`registry.rs:64-66`).

Actions are parsed by `lexer.rs` → `parser.rs` into `ast::Node::Action { pipe,
line }` (`ast.rs:22-27`); `{{/* comments */}}` are consumed by the lexer and
produce no node (`lexer.rs:107-132`). Value model is `Value` in `value.rs` —
`Null/Bool/Int/Float/Str/Html/List/Map`; `Value::Html` is the only "safe"
marker and has no sub-kind (no HTMLAttr/JS/JSStr/URL/Srcset/CSS counterparts of
Go's `content.go`).

Render-time context tracking, all in `render.rs`:

| Piece | Lines | Role |
|---|---|---|
| `Execution.html: Option<HtmlState>` | `render.rs:31,38-45` | per-render state, `None` for `Text` |
| `Node::Text` → `state.observe(text)` then `write(text)` | `render.rs:84-89` | text is written **verbatim**, state advanced from it |
| `Node::Action` → eval, then `html_action_text(state, text, value)`, then `observe(emitted)` | `render.rs:90-105` | escaper chosen **after** evaluation, from runtime state |
| `HtmlMode` (`Text/Tag/AttrValue/Script/Style/Comment`) | `render.rs:442-451` | coarse mode |
| `CssUrlState` | `render.rs:453-551` | `url(`/quote/paren tracking |
| `CssState` | `render.rs:553-639` | CSS string/comment/url tracking |
| `JsMode` + `JsState` | `render.rs:651-899` | strings, template literals + `${}`, `//`, `/* */`, regexp with 1-token lookbehind |
| `js_value_escaper`/`encode_json` | `render.rs:936-1008` | JSON value position |
| `HtmlState` (tag/attr/comment/raw-text/srcset) | `render.rs:1010-1220` | HTML mode machine |
| `html_action_text` | `render.rs:1222-1294` | escaper selection matrix |
| `filter_url`, `filter_srcset`, `normalize_url`, `escape_html_nospace`, `css_escape_string`, `css_value_filter`, `decode_css` | `render.rs:1301-1617` | escaper bodies |
| `escape_html`, `escape_js` | `value.rs:270-304` | base escapers |

Consequences of this shape: (a) literal text cannot be rewritten because it is
written before its own context is known; (b) an action can never be *rejected*,
only neutralized; (c) branch alternatives are indistinguishable at runtime —
whichever branch executes is the one that gets tracked; (d) a named template is
escaped by continuing the caller's state, which happens to work for the taken
path but cannot produce Go's per-input-context specialization.

**P3W replaced this shape.** The load-time pass now rewrites literal text and
attaches an ordered escaper chain to each action (Go's pipeline rewrite);
`render.rs` only evaluates the pipeline and applies the chain. The four
consequences above are gone except (d), which is exactly the open P4 residual.

`Text` kind takes the `None` path: it writes values exactly as
`text/template` would, with no escaping. That is the kind the production mail
layout uses
(`mail_templates.rs:149-159`, `layout_source()`; `Value::Html` inserted raw via
`html_content`, `mail_templates.rs:193-195`).

### 2.2 How Go does it

Go's escaping runs lazily on the **first `Execute`** (`template.go:96-115`
`(*Template).escape`), before any output, and mutates the parse tree. Note this
is "load/parse-time" from the caller's perspective: an error means nothing is
ever written. Per file (all paths relative to
`src/html/template/`):

| Go file | Lines | Contents |
|---|---|---|
| `context.go` | 311 | the `context{state, delim, urlPart, jsCtx, jsBraceDepth, attr, element, err}` tuple; 31 `state`s (`context.go:107-177`), 4 `delim`s (`:217-227`), 4 `urlPart`s (`:235-248`), 3 `jsCtx` (`:256-263`), 6 `element`s (`:274-288`), 7 `attr`s (`:296-311`); `eq`, `clone`, `mangle` |
| `transition.go` | 723 | one transition function per state (`:16-47`), byte scanners `eatTagName`/`eatAttrName`/`eatWhiteSpace`, `indexTagEnd`, `tSpecialTagEnd`, plus `decodeCSS`-driven CSS string/url tracking |
| `escape.go` | 1011 | the walk: `escape` dispatch (`:137-165`), `escapeAction` (`:172-280`), `ensurePipelineContains` (`:285-346`), `nudge` (`:453-466`), `join` (`:471-519`), `escapeBranch`/`escapeList`/`escapeListConditionally` (`:522-625`), `escapeTree`/`computeOutCtx` (`:628-720`), `escapeText`/`contextAfterText` (`:759-895`), `commit` (`:923-950`); internal `funcMap` of `_html_template_*` escapers (`:64-83`) |
| `js.go` | 489 | `nextJSCtx` one-token lookbehind (`:34-107`), `jsValEscaper` (JSON, nil→`null`, padding) (`:152-249`), `jsStrEscaper`/`jsTmplLitEscaper`/`jsRegexpEscaper` (`:254-279`), replacement tables (`:319-428`), `isJSType` (`:450-489`) |
| `css.go` | 260 | `endsWithCSSKeyword`, `isCSSNmchar`, `decodeCSS`, `cssEscaper`, `cssValueFilter` |
| `url.go` | 216 | `urlFilter`/`isSafeURL`, `urlEscaper`/`urlNormalizer` via `processURLOnto`, `srcsetFilterAndEscaper` |
| `html.go` | 270 | `attrEscaper`/`htmlEscaper`/`rcdataEscaper`/`htmlNospaceEscaper`, replacement tables, `htmlReplacer`, `stripTags`, `htmlNameFilter`, `commentEscaper` (returns `""`) |
| `attr.go` | 175 | the `attrTypeMap` table and `attrType` heuristics (`on*` → JS, `data-*`, `:href`, contains `src`/`uri`/`url` → URL) |
| `content.go` | 185 | the `HTML`/`HTMLAttr`/`JS`/`JSStr`/`URL`/`Srcset`/`CSS` tagged strings and `stringify` |
| `error.go` | 251 | 11 live `ErrorCode`s (plus the deprecated `ErrJSTemplate`) with documentation |

The five mechanisms that matter:

1. **Pipeline rewrite.** `escapeAction` computes an ordered escaper list
   (`urlfilter` → `urlnormalizer`/`cssescaper`, `attrescaper`/`nospaceescaper`,
   `jsvalescaper`, `rcdataescaper`, `htmlnamefilter`, `srcsetescaper`,
   `commentescaper`, …) and `commit` appends them to `Pipe.Cmds`
   (`ensurePipelineContains`), merging with a trailing predefined `html`/
   `urlquery` and dropping redundant pairs (`redundantFuncs`, `:392-412`).
   Escaping therefore happens *inside* the pipeline, on the evaluated value,
   and the parse tree is permanently changed.
2. **Text rewrite.** `escapeText` escapes literal `<` in text/RCDATA except
   after `<!DOCTYPE`, **deletes HTML comments entirely**, replaces a JS block
   comment with a space (or `\n` if it contained a line terminator), a CSS
   block comment with a space, JS/CSS line comments with nothing (terminator
   kept), and rewrites `<!--`, `<script`, `</script` inside JS string/regexp/
   template literals to `\x3C…` (`escape.go:736-754,759-832`).
3. **Static context algebra.** `nudge` (`:453`) handles "action right after
   `=`/in a tag"; `join` (`:471`) merges branch outputs and can produce
   `urlPartUnknown`/`jsCtxUnknown` or `ErrBranchEnd`; `computeOutCtx` plus an
   assume-and-verify fixed point (`:678-720`) handles recursive templates;
   `mangle` names a per-input-context copy of a named template.
4. **Validation.** The root template must end in `stateText`, else
   `ErrEndContext`. Ambiguous URL parts, non-final `html`/`urlquery`,
   unfinished JS regexp charsets/escapes, range re-entry divergence and
   `BadHTML` in names/unquoted values are all hard errors at escape time.
5. **Escaper binding.** Escapers are ordinary functions in the template's
   func map; they inspect Go *content types* via `stringify`, so
   `template.HTML` passes through `htmlEscaper` verbatim (and is tag-stripped by
   `attrEscaper`), while JS/URL escapers treat it as a plain string. In
   `html/template`, nil/missing values become `""` (not `<no value>`), because
   `stringify` skips untyped nil; this is a real behavioural difference from
   `text/template` (Appendix A, rows 31-35).

### 2.3 Differential probe (pre-port baseline)

35 representative vectors were run through Go `html/template` and the
pre-P3W crate (`TemplateKind::Html`). They are kept because they are the
measurement the decision was made on; Appendix D reports which rows now match.
Full table in **Appendix A**. The high-signal rows:

| Vector (data) | Go | Ferrobase before P3W |
|---|---|---|
| `<div><!-- hi {{.X}} --></div>` (`world`) | `<div></div>` | `<div><!-- hi world --></div>` |
| `<script>var a=1;// {{.X}}\n…` | comment content and `//` gone | `// yo` kept |
| `a < b` | `a &lt; b` | `a < b` |
| `<div` / `<div title="x` | `ErrEndContext` | renders |
| `{{if .C}}<a href="{{end}}{{.X}}` | `ErrBranchEnd` | renders `<a href="y` |
| ambiguous URL branch | `ErrAmbigContext` | renders `/p/y` |
| `<div class={{.X \| html}}>` | `ErrPredefinedEscaper` | renders |
| `<meta content="0; url={{.X}}">` | `#ZgotmplZ` | `javascript:alert(1)` **kept** |
| `<div {{.K}}="x">` (`class onload`) | `ZgotmplZ` | `class onload` **injected** |
| `<script type="text/plain">{{.X}}` (`<b>`) | `&lt;b&gt;` | `"\u003cb\u003e"` (still JS) |
| `{{.X}}` in text / `href` / `class` (nil) | `""` / `""` / `ZgotmplZ` | `&lt;no value&gt;` / `%3cno%20value%3e` / `&lt;no&#32;value&gt;` |
| `<textarea>{{.X}}</textarea>` | RCDATA escaping (`+`→`&#43;`, …) | plain HTML escaping |
| `/{{.X}}/` regexp charset | `ErrPartialCharset` | silently escapes |
| `{{.X \| urlquery}}` in `href` | `a&#43;b` | `a+b` |
| `<div class={{.X}}>` (`""`) | `ZgotmplZ` | `ZgotmplZ` (matches) |

### 2.4 Gap taxonomy

| # | Gap | Root cause | Reachable by a write-time tracker? |
|---|---|---|---|
| G1 | literal `<` in text not escaped | no text rewrite | no |
| G2 | HTML comments not removed | no text rewrite (content already written) | no (needs buffering) |
| G3 | JS/CSS comments not removed | no text rewrite | no |
| G4 | JS `<!--`, `-->`, `#!` comment states | tracker lacks states | yes (B) |
| G5 | no `ErrEndContext` | no static end-of-template check | no |
| G6 | no `ErrBranchEnd`/`ErrAmbigContext`/range re-entry | no context join | no |
| G7 | template calls not specialized per input context | runtime continuation instead of `mangle` | no (needs analysis) |
| G8 | `attr`-name value not filtered → attribute injection | `HtmlMode::Tag` falls through to `escape_html` | yes (B) |
| G9 | `meta content="…url=…"` not URL-filtered | no `stateMetaContent*` | yes (B) |
| G10 | `<script type=…>` non-JS types ignored (`text/plain` treated as JS) | no `isJSType`/`attrScriptType` | yes (B) |
| G11 | `<textarea>`/`<title>` treated as text, not RCDATA | no `stateRCDATA` | yes (B) |
| G12 | `+` not emitted as `&#43;`; NUL not `U+FFFD` | escaper tables incomplete | yes (B) |
| G13 | predefined `html`/`urlquery` merge/reject rules absent | no pipeline inspection | partly (B) |
| G14 | `urlquery` then attr escaping gives `+` not `&#43;` | same as G12 | yes (B) |
| G15 | JS regexp charset interpolation silently allowed | no error path | yes (B) |
| G16 | JS `jsCtx` after an action should become "div op" | tracker infers from emitted text | mostly OK |
| G17 | CSS `url(...)` not URL-normalized; no `?`/`#` URL-part tracking | `CssUrlState` is delimiter-only | yes (B) |
| G18 | `on*` attribute character references not decoded before tracking | no `html.UnescapeString` in attr state | yes (B) |
| G19 | `Value::Html` never stripped/filtered (Go filters it in URL/JS contexts) | no content types | design choice (see §3.6) |
| G20 | `Null`/missing prints `<no value>` (escaped) instead of `""` | Go's `stringify` drops untyped nil; `to_output_string` does not | yes (B, 5 lines) |

Post-P3W status: **G1–G6 and G8–G20 are closed**; **G7 (named-template
specialization) is the only open gap** and is P4. G19 is closed by the H2
decision (§3.6): `Value::Html` is Go content type `HTML`, so URL/JS escapers
filter it and `attrEscaper` tag-strips it instead of passing it through.
`ErrAmbigContext`/`ErrBranchEnd`/`ErrEndContext`/`ErrPartialCharset`/
`ErrPredefinedEscaper` are now reported as `TemplateError::Escape` with the Go
code and a per-node line, not silently rendered.

## 3. Option A — port the context/transition/escape pass (landed)

Closest parity; replaces the runtime tracker instead of stacking on it. The
text below is the design as accepted; Appendix D records where the
implementation differs (A2 storage, no P5 property tests yet).

### 3.1 Where the pass runs

At **load time**, inside `RegistryState` after the program is assembled:

- `load_string_with_kind`: after `parse(source)` in `registry.rs:198`.
- `build_sources` (multi-file): after all files are parsed and merged
  (`registry.rs:387-423`), so cross-file `{{template}}` calls are visible —
  this is *better* than Go, which errors `ErrNoSuchTemplate` if the callee is
  not defined when the escaping pass runs.
- Escape work only when `kind == Html`; `Text` must not be touched.
- Store the escape error in the existing `deferred: Option<TemplateError>` so
  `load_*` still never fails and `Renderer::render` reports it. This keeps the
  documented API and is observationally equivalent to Go's lazy escape (no
  output is written).
- `make()` stores the escaped program alongside the original; as implemented
  (A2), `RendererInner` gains `escaped: Option<Escaped>` and the escape error
  reuses `deferred`. `Renderer::template_names()` keeps reading the **original**
  `Parsed`, and `render` executes the escaped tree when present. Cache keys are
  unchanged: the escaper choice depends only on source + kind, not on the
  function map contents.

### 3.2 Carrying the escape plan (three shapes; A2 chosen)

The escape pass must attach to each action an ordered `Vec<Escaper>` and must
replace literal text. There are three ways to store that; the choice drives the
LOC and the API break, so it should be made explicitly:

**Decision: A2 (internal mirror IR) was implemented.** The public AST was left
alone, so no downstream embedder breaks on a new `Node::Action` field. The cost
the RFC warned about — a second executor — is confined to `render.rs`'s
`exec_escaped_nodes`; the engine produces `Escaped`/`ENode`/`EscaperStep` in
`escape.rs`. A1 and A3 were not used.

**A1 (RFC recommendation; not used) — extend `ast::Node::Action` with
`escapes: Vec<Escaper>` and rewrite `Node::Text.text` in place.** One executor,
one AST, ~40 lines of executor change; the escape pass rewrites a clone of
`Parsed`. Cost: `Node` is public (`lib.rs:75`, `ast.rs:12-27`), so adding a
field to a variant is a *public breaking change* — acceptable pre-1.0, and no
in-tree code outside the crate constructs `Node` (only `mail_templates.rs` uses
`Value`/`Renderer`). If public AST stability is required, ship a `Node::Action`
constructor and mark the module `#[doc(hidden)]` for the release.

**A2 (fallback) — internal mirror IR.** `Escaped { root: Vec<ENode>, templates:
BTreeMap<String, Vec<ENode>> }` with an `ENode` per `Node` variant and an
`Escaper` enum. Cost: ~120 lines of mirroring **plus a second `exec_nodes`**,
because `render.rs:75-249` is generic over `&[Node]`; duplicating it is ~250
lines that must stay in sync with the text-kind executor. Recommended only if
the public AST must not change.

**A3 (Go-literal) — append `Command::Func { name: "_html_template_*" }` to the
pipeline.** No AST shape change, but it leaks internal names into the public
AST, requires resolving those names in `call_function` ahead of the user
`FuncMap` (and rejecting shadowing), and makes the `Value::Html` pass-through
awkward: the bypass must be a per-escaper check rather than an
evaluate-then-decide step. Cheapest to write (~10 lines), worst to explain.

Under A1, `render.rs` drops `html: Option<HtmlState>`, both `observe` calls and
`html_action_text`; action emission becomes exactly:

```rust
let value = eval_pipeline(pipe)?;
let text = if matches!(value, Value::Html(_)) { value.to_output_string() }
           else { apply(escapes, &value) };   // Null -> "" (Go stringify)
write(&text)?;
```

If A2 is chosen instead, the same two lines live in a second executor.

The rest of this RFC assumes A1; the LOC table below is unchanged except that
A2 adds ~250 lines and A3 removes ~50.

### 3.3 Modules added

The implementation consolidated the six planned escaper modules into one
`escapers.rs` (with `attr_type`), and kept the planned `context.rs` /
`transition.rs` / `escape.rs` split:

| Module | Ported from | Rust lines (incl. unit tests) |
|---|---|---|
| `src/context.rs` | `context.go` | 594 |
| `src/transition.rs` | `transition.go` (+ `attr.go`'s table and `js.go`'s `nextJSCtx` for P1) | 3,253 |
| `src/escapers.rs` | `html.go`, `js.go`, `css.go`, `url.go`, `attr.go`, `content.go` | 3,351 |
| `src/escape.rs` | `escape.go` | 2,040 |
| `src/error.rs` additions | `error.go` codes | `EscapeCode` (11 Go codes + `Internal`) and `TemplateError::Escape` |
| **total** | **≈3,100 Go lines** | **≈9,238** |

The estimate in the original RFC (~2,950) was low because each ported module
carries its Go table tests. Deleted: the whole runtime tracker in `render.rs`
(2,704 → 659 lines: `HtmlState`, `JsState`, `CssState`, `html_action_text` and
the inline escaper bodies). `value.rs` keeps the small `escape_html`/`escape_js`
helpers because the `html`/`js` builtins still call them; the engine uses the
ported tables in `escapers.rs` instead.

Porting notes that will otherwise cost days:

- Work on `&[u8]` like Go: every delimiter Go scans for is ASCII, and byte
  indices are safe; `decodeCSS` produces UTF-8. Do **not** rewrite to
  `char`-based scanning — it changes consumed-length arithmetic.
- `decodeCSS` can be lifted from `render.rs:1554-1618` (already correct) and
  shared by `css.rs`/`transition.rs`.
- `transitionFunc` is a 30-entry dispatch; in Rust a `match` on `State` is
  clearer than an array and avoids index panics.
- `escapeText`'s buffer (`written`, `b`, `editTextNode`) collapses to building
  a `String` for the node.
- `jsBraceDepth: []int` → `Vec<isize>` because Go allows the `-1` sentinel
  before pop (`transition.go:350-354`).
- `jsWhitespace` is a 25-codepoint set; use a `matches!` helper, not a
  dependency.
- `attrTypeMap` must be ported wholesale (175 lines). The current
  `is_url_attribute` allowlist (`render.rs:1206-1211`) is narrower and misses
  `archive`, `classid`, `codebase`, `icon`, `longdesc`, `manifest`, `profile`,
  `usemap`, `xmlns`, `data-*`, `svg:href`/`xlink:href` and the
  contains-`src`/`uri`/`url` heuristic.

### 3.4 Named templates: `mangle`, derivation, fixed point

Go escapes a callee once per **input context** under a mangled name
(`context.go:58-83`). Ferrobase must do the same or `{{template "attrs"}}`
called from both `<div {{template "attrs"}}>` and text cannot be escaped
correctly. Plan:

- `escape_tree(name, ctx) -> (out_ctx, mangled_name)` with a memo
  `BTreeMap<(String, ContextKey), String>`; on first visit, clone the body,
  escape it under `ctx`, store it under `mangled_name`.
- Recursion: assume `out = ctx`, escape conditionally, retry once with the
  observed output exactly like `computeOutCtx`/`escapeTemplateBody`
  (`escape.go:678-720`). If neither holds → `ErrOutputContext`.
- `Node::Template.name` in the escaped tree stores the mangled key; the
  original `Parsed` (and therefore `Renderer::template_names()`,
  `registry.rs:90-92`) keeps the source names, so the public API is unchanged
  under either storage shape (§3.2).
- `Render`'s `node.template_depth` guard stays as a runtime backstop.

This is the one part that can be **deferred**: a phase-1 implementation that
escapes callees under the caller's context on the fly is wrong for multi-context
call sites but no worse than today; it must then emit `ErrOutputContext` rather
than silently diverging.

**As implemented:** the "emit `ErrOutputContext` instead of guessing" half is
in place — any reachable `{{template}}` in an `Html` template is deferred as an
escape error with an explicit "requires PARSER-P4" message, which is why the
three corpus rows are *blocked* rather than silently wrong. The specialization
itself (mangle/derivation/fixed point) is **P4 and still open**; it is the only
open RFC 0005 phase.

### 3.5 Error model (implemented)

Implemented in `error.rs` (the 11 Go codes plus `EscapeCode::Internal`, which
replaces Go's panics):

```rust
pub enum EscapeCode { AmbigContext, BadHtml, BranchEnd, EndContext,
                      NoSuchTemplate, OutputContext, PartialCharset,
                      PartialEscape, RangeLoopReentry, SlashAmbig,
                      PredefinedEscaper, Internal }
TemplateError::Escape { code: EscapeCode, line: usize,
                        template: String, message: String }
```

- `Display`: Go-style `html/template:{template}:{line}: {message}` (Go prints a
  `file:line:col` `loc` when the node is known; Ferrobase text nodes have no
  column, so this is an accepted divergence, §6).
- `line()` returns `line`. `has_deferred_error()` now also reports escape
  failures (document this; `MailTemplateEngine::new` is `Text`, so unaffected).
- `TemplateError` is a public enum: adding a variant is a pre-1.0 breaking
  change for exhaustive matches. In-tree only `mail_templates.rs` formats it
  generically. Recommend marking the enum `#[non_exhaustive]` in the same PR.
- Do **not** reuse `TemplateError::Parse`: Go distinguishes parse from escape
  errors, and tests will want `code`.

### 3.6 `Value::Html` — the H1/H2 decision (H2 implemented)

- `Value` is unchanged; so is `TemplateRegistry`/`Renderer` except the new
  error variant. H2 was implemented **without widening the public enum**: the
  escapers inspect `stringify(value)`, which maps `Value::Html` to Go's
  `contentTypeHTML`; the other Go content types (`HTMLAttr`/`JS`/`JSStr`/`URL`/
  `Srcset`/`CSS`) exist internally in `escapers::ContentType` (needed by
  `attrTypeMap`) but stay unreachable from the crate's data model.
- **H2 (chosen and implemented) — `Value::Html` follows Go content types.**
  A safe value is not tag-stripped in text/RCDATA (`htmlEscaper`/`rcdataEscaper`; RCDATA still applies Go's normal replacement table),
  tag-stripped in attributes (`attrEscaper`), and URL-filtered or JSON-escaped
  in URL/JS contexts, exactly like `template.HTML` in Go. This **closes G19**
  and is the reason H1 was not taken.
- **H1 (rejected) — top-level `Value::Html` bypasses the escaper chain in every
  context.** It would have kept
  `html_kind_escapes_actions_but_not_safe_html` and the old `render.rs`
  pass-through literally true, but by definition it leaves G19 open: safe HTML
  reaching `<a href="{{.X}}">` or `<script>var x={{.X}}</script>` would not be
  filtered. The tests were updated to the Go-correct expectations instead of
  preserving the divergence.
- `{{.X \| html}}`: the trailing predefined escaper is merged, so
  `{{html .Name}}` still escapes once and `{{.X | html | printf}}` becomes
  `ErrPredefinedEscaper` (it used to double-escape). Both are Go-correct.
- nil/missing becomes `""` in HTML kind instead of the escaped `<no value>`,
  and `<a href="{{.X}}">` becomes `""` instead of `%3cno%20value%3e`; this is
  implemented and locked by the corpus (G20).
- `TemplateKind::Text` is untouched — that is the compatibility guarantee that
  keeps the mail layout and the oracle safe.
- An unstyled HTML template now fails at escape time if it has unbalanced
  tags/comments or ambiguous branches. That is the point of the change, but it
  is a behaviour break for the public `Html` kind and carries a release note
  ("`Html` now validates like `html/template`; use `Text` for fragments").
- Still not claimed: the remaining Go content types have no public `Value`
  variants, so there is no way for a caller to pass a pre-validated JS
  expression or URL. A future `Value::Safe(SafeKind, String)` is a separate
  RFC; it is not required for G19's escapers.

### 3.7 Effort, risk

| Dimension | Assessment |
|---|---|
| Effort | **12–18 engine days** for one dev who can read Go (P0–P5 below). **6–8 days** for a "root contexts only, no multi-context callee specialization, no range re-entry" milestone that already fixes G1–G6, G8–G14, G17, G18, G20. |
| LOC | ≈2,950 new, ≈1,150 deleted, net ≈+1,800 (crate currently 5,350). |
| Dependencies | none; no new crates (property tests must be hand-rolled, or `RUST_DEPENDENCIES.md` must be updated). |
| Risk to 537/537 | **None measurable.** No in-tree production code uses `TemplateKind::Html`; the oracle compares HTTP/JSON and never rendered HTML (Appendix B). Gate is compile + existing tests. |
| Risk to existing users | Behavioural: `Html` templates that are currently tolerated may now be rejected; nil prints `""`; `html` mid-pipeline errors. Documented break; the only API change outside `ast` is the error variant (A1 adds a field to the public `Node::Action`, see §3.2). |
| Maintenance risk | **Lower than today**: 1,177 lines of bespoke tracker replaced by a documented port with a Go test corpus. Future Go changes can be diffed. |
| Subtle failure modes | UTF-8/byte index arithmetic, `jsCtx` propagation, `urlPart` joins, recursive-template fixed point, text-node offsets for error line numbers. Mitigated by the vector corpus (Appendix B) and property tests. |

**Actual outcome:** the port landed in phases P1/P2/P3E/P3W and deleted the
tracker as estimated, but the final size was larger (~9.2k lines including the
ported table tests) and the P5 property/idempotence tests were not written.
P4 remains; it is the only phase whose "subtle failure mode" (recursive-template
fixed point) is still unexercised by the strict corpus.

## 4. Options B and C (historical)

### 4.1 Option B — incremental runtime fixes

Keep `HtmlState`; extend it. Realistic scope:

| Change | File | LOC |
|---|---|---|
| `attr`-name state + `htmlNameFilter` (G8) | `render.rs` (`advance_tag`, `html_action_text`) | 60 |
| `meta content` `url=` sub-state (G9) | `render.rs` (`HtmlState`, `CssState`-style) | 50 |
| `isJSType` + `attrScriptType` (G10) | `render.rs` | 60 |
| RCDATA `<textarea>`/`<title>` (G11) | `render.rs` (`HtmlMode`, `finish_tag`, `advance_raw`) | 40 |
| escaper table fixes: `+`→`&#43;`, NUL→`U+FFFD`, `Null`→`""`, Go JS tables (G12/G14/G20) | `value.rs`, `render.rs` | 45 |
| JS `<!--`/`-->`/`#!` states, regexp-charset error (G4/G15) | `render.rs` (`JsMode`, `JsState`) | 70 |
| CSS line comments, `url(...)` normalization, `?`/`#` part tracking (G17) | `render.rs` (`CssState`) | 70 |
| `on*` character-reference decoding (G18) | `render.rs` | 30 |
| reject non-final/trailing predefined `html`/`urlquery` (G13) | `render.rs` (`html_action_text` needs the pipe, not just the value) | 40 |
| **total** | | **≈460 + ~150 test lines, 3–5 days** |

What B **cannot** do, at any LOC: remove HTML/JS/CSS comments from output (the
text has already been written; only a pre-pass over text nodes could, which is
half of Option A), escape literal `<`, reject `ErrEndContext`, detect
`ErrBranchEnd`/`ErrAmbigContext`, or specialize callees. B also leaves
`render.rs` growing past 2,000 lines and keeps the "safe but not Go-identical"
framing in the docs.

**Verdict:** justified as a 3-day stopgap *only* if A is deferred beyond the
next release, and mainly to close G8/G9 (the two injection classes) plus
G10/G11/G12. State plainly in `PARITY_STATUS.md` that it does not close the
residual.

### 4.2 Option C — port/embed a JS/CSS tokenizer, keep the HTML runtime tracker

- A real JS tokenizer (strings, template literals, regexp vs division by
  grammar, comments, ASI-independent token classes) is ~800–1,200 LOC; a CSS
  tokenizer per Syntax Level 3 is ~400–600 LOC, or an unvetted dependency in a
  security-sensitive crate (rejected: `RUST_DEPENDENCIES.md` is audited).
- The premise is wrong: **Go has no full JS/CSS parser either.** `tjs`/
  `tJSDelimited`/`nextJSCtx` are exactly a lexer with one-token lookbehind, and
  `tCSS` is a delimiter scan. Matching Go means reproducing its approximations;
  a better tokenizer *diverges* (e.g. `if (ok) /re/.test(x)` is a regexp to a
  real tokenizer but value position to Go, so escaping differs).
- It leaves G1, G2, G3, G5, G6, G7 untouched — the six unreachable classes and
  the ones users actually notice.

**Verdict: reject.** Highest cost, lowest parity gain. If JS precision is ever
wanted beyond Go, that is a different product decision, not parity work.

### 4.3 Comparison

| | A (port + rewrite) | B (incremental) | C (tokenizers) |
|---|---|---|---|
| G1/G2/G3 comments & literal `<` | ✅ | ❌ | ❌ |
| G5/G6/G7 static validation | ✅ | ❌ | ❌ |
| G8/G9 injection classes | ✅ | ✅ | ❌ |
| G10–G18, G20 | ✅ | ✅ | partial |
| Exact Go escaper bytes | ✅ | partial | partial |
| Net LOC | +1,800 | +460 | +1,500–1,800 |
| Replaces bespoke tracker | removes 1,177 lines | none | none |
| Effort | 12–18 d | 3–5 d | 10–15 d |
| 537 risk | ~0 | ~0 | ~0 |
| API compat | `Value`/registry yes; +error variant; `Html` semantics change | yes | yes |
| Closes the residual | **yes** | no (documents it) | no |

## 5. File-level plan and delivery status

Phases were ordered so that everything except P3/P4 could run in parallel. The
status below is the delivered result, not the plan.

### P0 — measurement harness — ✅ done

- Delivered `tools/context-vectors/main.go` + `cases.json` → generated
  `corpus.json` (Go 1.26.4, exact bytes or `ErrorCode` per case).
- Delivered `crates/ferrobase-template/tests/context_vectors.rs`; it uses
  `serde` (a dev-dependency) rather than the dependency-free reader the plan
  assumed, and it is where `KNOWN_GAPS` lives.
- The corpus has **196 cases**, not 250: it covers every state family and the
  deterministic vectors that matter, and the remaining P4 rows are deliberate.
- Gate met: default run green; `CONTEXT_VECTORS_STRICT=1` is **196 cases, 193
  pass, 3 P4 gaps, 0 fail**.

### P1 — context + transition — ✅ done

- `src/context.rs`: `Context`, `State` (Go's `stateDead` kept for enum
  diffability but unreachable), `Delim`, `UrlPart`, `JsCtx`, `Attr`, `Element`,
  `eq`, `ContextKey`; `join`/`nudge` live in `escape.rs` (they need the AST).
- `src/transition.rs`: every transition function, `eat_*`, `indexTagEnd`,
  `decodeCSS`, `attr_type`, `next_js_ctx`.
- Unit tests ported; gate `cargo test -p ferrobase-template --lib` green.

### P2 — escapers and tables — ✅ done

- Delivered as one `src/escapers.rs` (not five files): the Go `html`/`js`/`css`/
  `url`/`attr`/`content` ports plus `stringify` and `ContentType`.
- The `escape_spec` contract is `stringify` + `Escaper::apply`: `Null` → `""`,
  `Str` → contents, `Html` → `ContentType::Html`, other →
  `to_fmt_string()`.
- Unit tests ported from the Go table tests; lib suite green.

### P3E — escape engine — ✅ done

- `src/escape.rs`: the escaped tree (A2, §3.2), `escape_nodes`,
  `escape_branch` (if/with/range with double-escape join, no
  break/continue), `escape_text` (comment removal, `<` escaping, doctype,
  special-script-tag), `escape_action` (escaper list, predefined-escaper
  rules, comment/name/srcset selections), `escape_tree` (phase 1:
  caller-context only), `commit` equivalents.
- `src/error.rs`: `EscapeCode` (11 Go codes + `Internal`) and
  `TemplateError::Escape`.

### P3W — wiring — ✅ done

- `src/registry.rs`: runs the pass for `TemplateKind::Html` and stores either the
  escaped plan or a deferred `TemplateError::Escape`; `Text` is untouched.
- `src/render.rs`: the tracker is deleted (`HtmlMode`/`HtmlState`/`Css*`/`Js*`/
  `html_action_text` and the inline escaper bodies); the executor evaluates the
  pipeline and applies the escaped action's chain. 2,704 → 659 lines.
- Gate met: strict corpus green except the 3 P4 rows; **154** template tests
  green (84 lib + 66 rendering + 2 vectors + 2 doctests);
  `cargo test -p ferrobase-api mail_templates` byte-identical.

### P4 — callee specialization — ⛔ open (only open phase)

- `mangle`, derivation memo, `compute_out_ctx` fixed point,
  `ErrOutputContext`/`ErrNoSuchTemplate`.
- Current behaviour: a reachable `{{template}}` in an `Html` template is
  rejected with `ErrOutputContext` and an explicit "requires P4" message, so
  the three corpus rows are blocked, never silently wrong:
  `template/call-attr`, `template/call-text`, `template/call-text-context`.
- Gate not met: corpus rows with `{{template}}` called from two contexts; the
  `{{define "attrs"}}` URL case from `error.go:120-130`.

### P5 — hardening and docs — 🟡 partial

- Docs updated (this pass: RFC, `PARITY_STATUS`, `REMAINING_ALIGNMENT`,
  `DOCS_PARITY`, `todo`, `release-readiness`, `progress`, `README`).
- **Not done:** the hand-rolled property tests and the "re-escaping is a no-op"
  idempotence test. Do not describe P5 as complete.
- The one-shot `SKIP_BUILD=1 npm run compat:oracle` gate reported 537/537 in
  the P3W run (historical); the final combined gate on the merged tree
  `392fddd` re-confirmed **537/537 on both runs** with clean clippy/fmt and a
  40-page site build (see `PARITY_STATUS.md`).

### Parallelization

```
P0 (tool + corpus) ─┬─> P3E (engine) ─> P3W (wiring) ─> P4 (templates) ─> P5
P1 (context/transition) ─┤
P2 (escapers/tables) ────┘
```

P1 and P2 shared only `Context`/`Value`/`decodeCSS`; P0 ran concurrently. P3E
and P3W are single-owner because they touch the render hot path. P4 is
independently shippable behind a follow-up PR; P3W already returns
`ErrOutputContext` for the cases P4 will specialize.

### Acceptance tests (delivered)

1. `crates/ferrobase-template/tests/context_vectors.rs` — 196-vector Go corpus,
   exact bytes or `EscapeCode`; strict mode has 0 non-P4 failures.
2. `tests/rendering.rs` — 66 tests, including the `html_kind_*` regression net.
   Tests that asserted the old neutralization (comment kept, safe HTML never
   filtered, nil as `<no value>`) were given Go-vector expectations; the
   pre-port count was 46.
3. Unit suites: `ferrobase-template` lib 84 tests (context/transition/escapers/
   escape), plus 2 doctests.
4. Property tests as in P5 — **not written** (see P5).
5. `cargo test -p ferrobase-api mail_templates` — golden layout fixtures
   byte-identical (proves `Text` kind untouched).
6. `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --check`
   — **PASS at the final combined gate on `392fddd`** (clippy exit 0 / 0
   warnings; fmt exit 0 / no diff).
7. Final `compat:oracle` — **537/537 on both runs** at the final gate (run1 and
   run2 identical); the earlier P3W-run 537/537 is historical.

## 6. What cannot, or should not, be matched exactly

Accepted residual (recommend recording these as such, not as defects):

1. **`text/template` semantics stay a subset.** No `break`/`continue`,
   `{{else with}}`/`{{else range}}`, methods, pointers/structs, `missingkey`
   option, or non-`i64`/`f64` numerics (`lib.rs:41-58`). Therefore Go's
   `stateDead`, `joinRange` break/continue contexts, and the
   `ErrRangeLoopReentry` line rewriting for those nodes cannot exist. The
   *re-entry check* itself (double escaping a range body) can and should be
   implemented.
2. **Error text, not error codes.** Go's `Error.Error()` prints
   `html/template:{name}:{line}:{col}: …` using `parse.Tree.ErrorContext`
   (`error.go:234-245`); Ferrobase has per-node lines but **no columns** and no
   `parse.Node` formatting. Match: `EscapeCode` + line + template name. Do not
   chase descriptions such as
   `{{if}} branches end in different contexts: {stateURL delimDoubleQuote …}`
   (the `{…}` is Go's `context.String()` internals). The message text is
   Ferrobase's own; the code, line and `html/template:` prefix follow Go.
3. **`parse.Node` sharing panics.** Go panics on duplicate node edits/infinite
   loops (`escape.go:819-821,898-919`). Not reproducible and not desirable;
   the pass returns `EscapeCode::Internal` instead.
4. **Go version knobs.** `godebug` toggles `htmlmetacontenturlescape` and
   `jstmpllitinterp` (`escape.go:167-169`, `:230-239`) change behaviour between
   Go versions. The port pins Go 1.26.4 (both enabled) in the module docs and
   the corpus.
5. **Content types.** `Value` has no `HTMLAttr`/`JS`/`JSStr`/`URL`/`Srcset`/
   `CSS` markers (`content.go:13-94`). The escapers model `ContentType`
   internally and map `Value::Html` to Go's `HTML` (H2), so URL/JS filtering
   and attribute tag-stripping **are** reproduced; what remains is that a
   caller cannot *declare* a pre-validated JS expression or URL. A future
   `Value::Safe(SafeKind, String)` is a separate RFC and is not required for
   G19.
6. **Go's own unsoundness/approximations.** `template.HTML` is trusted
   (documented as dangerous); the regexp-vs-division heuristic is
   acknowledged-wrong for `x = ++/foo/i`; `on*` attribute values are entity-
   decoded only in the "rest of node" path; `srcset` splits on commas; there is
   no HTML5 tree construction (SVG/MathML/`<template>` content, CDATA,
   foster-parenting). All of these are *equal* ignorance in Go; do not exceed
   Go, and do not try to.
7. **Attribute-type map drift.** The port freezes Go 1.26's `attrTypeMap`. The
   Go version is recorded in the module docs and the corpus so an upgrade can
   be diffed mechanically.
8. **Additions that would break Ferrobase callers.** `ErrEndContext` for the
   root template rejects templates that used to render as fragments. This is
   correct for `Html` (Go-compatible) and opt-out is `TemplateKind::Text`, which
   is already the escape hatch. No third "HtmlLenient" kind was added.
9. **`html`/`urlquery` as user-overridable names.** Ferrobase allows
   `add_func` to replace builtins; the pass applies Go's name-based
   `predefinedEscapers` check regardless, and shadowing `html` still triggers
   the rule.
10. **Entity decoding is an approximation.** Go's `html.UnescapeString` has no
    dependency-free port here. `unescape_html` decodes numeric character
    references and the XML named set (`amp`, `lt`, `gt`, `quot`, `apos`,
    `nbsp`); other named entities are copied through unchanged. This is enough
    for the attribute-quoting corpus and is a documented residual, not a
    security hole (unknown entities stay literal).

## 7. Decisions taken

1. `TemplateKind::Html` **is** a supported product surface (the escape engine
   exists because the product needs it); Option A was chosen, not Option B.
2. The two semantics changes in §3.6 were accepted: nil/missing → `""` and
   mid-pipeline `html` → `ErrPredefinedEscaper`. `TemplateError::Escape` was
   added (a pre-1.0 public enum addition) with `EscapeCode`.
3. P4 was allowed to slip: P3W returns `ErrOutputContext` for reachable
   `{{template}}` cases instead of guessing, and this RFC records P4 as the only
   open phase. H2 was chosen over H1 (§3.6).

---

## Appendix A — differential probe (pre-port baseline, Go 1.26.4 vs crate)

`<Go>` = `html/template` output/error; `<FB>` = Ferrobase
`TemplateKind::Html` output **before P3W**. Data are JSON-equivalent values.
This table is the historical measurement; Appendix D lists which rows the
landed engine now matches.

| # | Template (data) | Go | Ferrobase |
|---|---|---|---|
| 1 | `<div><!-- hi {{.X}} --></div>` (`world`) | `<div></div>` | `<div><!-- hi world --></div>` |
| 2 | `a<!--x-->b` | `ab` | `a<!--x-->b` |
| 3 | `<script>var a=1;// {{.X}}\nvar b=2;</script>` (`yo`) | `<script>var a=1;\nvar b=2;</script>` | `<script>var a=1;// yo\nvar b=2;</script>` |
| 4 | `<script>/* {{.X}} */var b=2;</script>` (`yo`) | `<script>  var b=2;</script>` | `<script>/* yo */var b=2;</script>` |
| 5 | `<style>/* {{.X}} */ a{…}</style>` (`yo`) | `<style>   a{…}</style>` | `<style>/* yo */ a{…}</style>` |
| 6 | `<style>// {{.X}}\na{…}</style>` (`yo`) | `<style>\na{…}</style>` | `<style>// yo\na{…}</style>` |
| 7 | `a < b` | `a &lt; b` | `a < b` |
| 8 | `<!DOCTYPE html><p>a < b</p>` | `<!DOCTYPE html><p>a &lt; b</p>` | `<!DOCTYPE html><p>a < b</p>` |
| 9 | `<div` | `ErrEndContext` | `<div` |
| 10 | `<div title="x` | `ErrEndContext` | renders |
| 11 | `{{if .C}}<a href="{{end}}{{.X}}` | `ErrBranchEnd` | `<a href="y` |
| 12 | `<a href="{{if .C}}/p/{{else}}/s?q={{end}}{{.X}}">` | `ErrAmbigContext` | `<a href="/p/y">` |
| 13 | `<a href="{{.X \| urlquery}}">` (`a b`) | `a&#43;b` | `a+b` |
| 14 | `<div>{{.X \| html \| printf "%s"}}</div>` (`<b>`) | `ErrPredefinedEscaper` | `&amp;lt;b&amp;gt;` |
| 15 | `<div class={{.X \| html}}>` (`a`) | `ErrPredefinedEscaper` | `<div class=a>` |
| 16 | `<div class={{.X}}>` (`""`) | `class=ZgotmplZ` | `class=ZgotmplZ` |
| 17 | `<img srcset="{{.X}}">` (`a.png 1x, javascript:x 2x`) | `a.png 1x,#ZgotmplZ` | `a.png 1x,#ZgotmplZ` |
| 18 | `<meta content="0; url={{.X}}">` (`javascript:alert(1)`) | `#ZgotmplZ` | `javascript:alert(1)` |
| 19 | `<script type="application/json">{{.X}}` (map `{"a":"<b>"}`) | `{"a":"\u003cb\u003e"}` | same — JSON is JS in Go too (match) |
| 20 | `<script type="text/plain">{{.X}}` (`<b>`) | `&lt;b&gt;` | `"\u003cb\u003e"` (still JS) |
| 21 | `<textarea>{{.X}}</textarea>` (`<b>`) | `&lt;b&gt;` | `&lt;b&gt;` |
| 22 | `<script><!-- {{.X}}\nvar a=1;</script>` (`yo`) | `<script>\nvar a=1;</script>` | kept `<!-- "yo"` |
| 23 | `<script>var r = /{{.X}}/;</script>` (`a/b`) | `/a\/b/` | `/a\/b/` |
| 24 | `<script>var r = /[{{.X}}]/;</script>` (`ab`) | `ErrPartialCharset` | `/[ab]/` |
| 25 | `<style>a{content:"{{.X}}"}</style>` (`x"y`) | `x\22y` | `x\22y` |
| 26 | `<style>a{background:url({{.X}})}</style>` (`javascript:alert(1)`) | `url(#ZgotmplZ)` | `url(#ZgotmplZ)` |
| 27 | `<style>a{color:{{.X}}}</style>` (`expression(alert(1))`) | `ZgotmplZ` | `ZgotmplZ` |
| 28 | `<div {{.K}}="x">` (`class`) | `class="x"` | `class="x"` |
| 29 | `<div {{.K}}="x">` (`class onload`) | `ZgotmplZ="x"` | `class onload="x"` |
| 30 | `<script>var x = [{{range .L}}'{{.}},{{end}}]</script>` (a,b) | `ErrRangeLoopReentry` | `["a","b",]` |
| 31 | `{{.X}}` (nil) | `""` | `&lt;no value&gt;` |
| 32 | `{{.X}}` (missing key) | `""` | `Err(MissingKey)` |
| 33 | `<script>var x={{.X}}</script>` (nil) | ` null ` | ` null ` (match) |
| 34 | `<div class={{.X}}>` (nil) | `ZgotmplZ` | `&lt;no&#32;value&gt;` |
| 35 | `<a href="{{.X}}">` (nil) | `""` | `%3cno%20value%3e` |

Rows 16, 17, 19, 21, 23, 25-28 and 33 already matched before the port. Rows 31,
32, 34 and 35 were the nil / `stringify` divergence (G20, now closed); row 12
showed the runtime tracker silently picking the taken branch (now an
`ErrAmbigContext`); rows 19-20 show why the JSON case is *not* a gap but the
`text/plain` case is. Appendix D gives the post-port disposition.

## Appendix B — why the 537-case oracle is not at risk

- The only production construction of a template renderer is
  `MailTemplateEngine::new` → `registry.load_string(&layout_source())`
  (`mail_templates.rs:149-159`), i.e. `TemplateKind::Text`.
- `grep` for `TemplateKind::Html` / `load_string_with_kind` outside
  `crates/ferrobase-template/` returns nothing.
- The oracle (`tests/compat/**`) compares HTTP status/headers/JSON bodies. No
  golden file contains the mail layout (`DOCTYPE html PUBLIC`), and every
  `/api/settings/test/email` case is a 4xx validation path. SMTP-sent bodies
  are not compared.
- Therefore the only oracle-relevant invariant is "`Text` kind output is
  byte-identical", which P3 must enforce by gating the pass on
  `kind == Html` and by the five `mail_templates` golden fixtures.

## Appendix C — Go source anchors used

`src/html/template/` relative to the Go 1.26.4 GOROOT:

- Escape trigger: `template.go:96-115`; sticky `escapeErr` `template.go:22-34,
  153-163`.
- Walk/rewrite: `escape.go:24-47`, `:137-165`, `:172-280`, `:285-346`,
  `:453-466`, `:471-519`, `:522-559`, `:585-625`, `:628-674`, `:678-720`,
  `:759-832`, `:836-895`, `:923-950`.
- Context tuple and enums: `context.go:20-34`, `:58-83`, `:107-177`,
  `:217-227`, `:235-248`, `:256-263`, `:274-288`, `:296-311`.
- Transitions/scanners: `transition.go:16-47`, `:53-80`, `:92-145`,
  `:202-208`, `:227-264`, `:271-281`, `:284-360`, `:362-455`, `:459-507`,
  `:509-620`, `:627-649`, `:655-722`.
- Escapers: `js.go:34-107,152-279,319-489`; `css.go:17-259`;
  `url.go:34-216`; `html.go:15-270`; `attr.go:19-175`; `content.go:13-185`.
- Errors: `error.go:46-232`; predefined escapers `escape.go:350-412`.
- Tests to mine: `escape_test.go` (18 funcs, ≈374 table entries),
  `transition_test.go` (16), `js_test.go` (129), `css_test.go` (111),
  `url_test.go` (17), `html_test.go`, `content_test.go`, plus
  `testdata/*.tmpl`.
## Appendix D — P3W landing report (2026-12-02, `18034a4`)

**Engine.** `TemplateKind::Html` is now a one-time load-time rewrite, like Go:
`registry.rs` runs `escape_with_name` after parsing (and after multi-file
assembly) and stores either the escaped plan or a deferred
`TemplateError::Escape`; `render.rs` evaluates pipelines and applies the
per-action escaper chain. The runtime context tracker (`HtmlState`, `JsState`,
`CssState`, `html_action_text`, the inline CSS/URL/JS escaper bodies) is
deleted. `TemplateKind::Text` still executes the unmodified tree, which is the
byte-identical guarantee for the mail layout and the oracle.

**H1 → H2.** H2 is implemented: `escapers::stringify` maps `Value::Html` to
Go's `contentTypeHTML`, so the escapers treat it exactly like `template.HTML`
(trusted in text/RCDATA, tag-stripped in attributes, URL-filtered/JSON-escaped
in URL/JS). H1 (unconditional verbatim pass-through at the top level) was
rejected because it keeps **G19** open. The public `Value` enum was not
widened; other Go content types remain internal (`ContentType`) and
unreachable from callers.

**Corpus.** `tools/context-vectors/corpus.json` is generated by the Go 1.26.4
program and has **196 cases**. Strict mode (`CONTEXT_VECTORS_STRICT=1`):

```
context vectors (Go go1.26.4): 196 cases, 193 pass, 3 expected gaps, 0 fail
known gaps by class: P4=3
```

The three P4 rows are `template/call-attr`, `template/call-text` and
`template/call-text-context`; each is refused with `ErrOutputContext` rather
than rendered with a guessed context, so they are blocked, not silently wrong.

**Tests.** `cargo test -p ferrobase-template`: **154 passed / 0 failed / 0
ignored** = 84 lib + 66 `rendering.rs` + 2 `context_vectors.rs` + 2 doctests.

**Remaining limits (exhaustive for this RFC).**

1. **P4 named-template specialization** — `mangle`/derivation/fixed point; the
   3 corpus rows above. This is the only open phase.
2. **Entity/HTML approximations** — `unescape_html` decodes numeric references
   and the XML named set only (other named entities pass through), and Go's own
   HTML approximations are inherited unchanged (`srcset` comma split, no HTML5
   tree construction, `on*` entity decoding restricted to the node-rest path,
   regexp-vs-division heuristic).
3. **Go error text/columns** — `TemplateError::Escape` carries the Go
   `EscapeCode`, line and template name plus a Ferrobase message; it does not
   reproduce Go's `file:line:col` prefix or `context.String()` internals.
4. **Not claimed** — the P5 property/idempotence tests and a public
   `Value::Safe` content-type surface.
