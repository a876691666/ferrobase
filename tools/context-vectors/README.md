# Context vectors — Go `html/template` golden corpus

P0 measurement harness for [RFC 0005](../../docs/rfc/0005-template-context-parser.md)
("Closing the `html/template` contextual-analysis residual"). It captures what
Go's standard-library `html/template` actually emits for a curated set of
templates, then asserts that `ferrobase-template`'s
`TemplateKind::Html` renderer emits the same bytes (or reports the same escape
error code).

This directory and the Rust test are **measurement only**:

- no production `render.rs` changes;
- no third-party Go modules (only `html/template` and other standard-library
  packages);
- the Rust side uses `serde_json` only as a dev/test dependency.

The corpus sizes the problem for P1/P2: 186 cases today, structured so it can grow
to the RFC's 250 without changing the harness.

## Files

| Path | Role |
|---|---|
| `cases.json` | Hand-written input: `name`, `category`, `template`, `data`. |
| `corpus.json` | Generated golden file: the same cases plus exact `expect`. Committed; do not hand-edit. |
| `main.go` | Generator/checker. Executes every case with Go `html/template`. |
| `go.mod` | Pins the Go reference version; no `require` lines. |
| `../../crates/ferrobase-template/tests/context_vectors.rs` | Rust harness, strict comparison and the known-gap table. |

## Requirements

- Go **1.26.4** — the version pinned by RFC 0005 and recorded in
  `corpus.json`. `cases.json` records the same pin; the generator refuses to run
  under a different Go release so a Go upgrade is always a deliberate,
  reviewable corpus change.
- The workspace Rust toolchain (`rust-version` from the workspace `Cargo.toml`).

## Commands

From `tools/context-vectors/`:

```sh
go run .            # verify corpus.json is up to date (exit 1 on drift)
go run . -write     # regenerate corpus.json from cases.json
```

From the repository root:

```sh
# The normal P0 gate: green when current behavior matches every non-gap case.
cargo test -p ferrobase-template --test context_vectors -- --nocapture

# P1/P2 progress view: ignore the gap table and fail on every divergence.
CONTEXT_VECTORS_STRICT=1 cargo test -p ferrobase-template --test context_vectors -- --nocapture

cargo fmt --all -- --check
cargo clippy -p ferrobase-template --all-targets -- -D warnings
```

The default run prints a one-line summary such as:

```text
context vectors (Go go1.26.4): 186 cases, 122 pass, 64 expected gaps, 0 fail
known gaps by class: G1=5 G10=2 G12=13 ...
```

`CONTEXT_VECTORS_STRICT=1` prints `122 pass, 0 expected gaps, 64 fail` — the P0
baseline the RFC describes.

## Corpus format

`cases.json` is the source of truth. A case is:

```json
{
  "name": "url/href-javascript",
  "category": "url",
  "template": "<a href=\"{{.X}}\">",
  "data": { "X": "javascript:alert(1)" }
}
```

`data` is ordinary JSON and is mapped to the crate's `Value`:

| JSON | `Value` |
|---|---|
| `null` | `Null` |
| `true` / `false` | `Bool` |
| integer | `Int` |
| non-integer number | `Float` |
| string | `Str` |
| array | `List` |
| object | `Map` |
| `{"__html__": "..."}` | `Html` |

`__html__` is the corpus encoding of Go's `template.HTML`; it exists so the
generator can pass a trusted value and the Rust harness can construct
`Value::Html`. It is the only non-JSON extension.

After running the generator, each case in `corpus.json` gains exactly one of:

```json
"expect": { "output": "<a href=\"#ZgotmplZ\">" }
```

or

```json
"expect": { "error_code": "ErrEndContext" }
```

`output` is the exact byte sequence Go wrote. `error_code` is the
`html/template.ErrorCode` name reported at escape time (Go 1.26 has no
`String()` method for `ErrorCode`, so the generator maps the constants
explicitly). Parse errors and non-template execution failures abort generation:
a corpus case must either render or produce an escape error.

The generator sorts cases by category and name, escapes no HTML in the JSON
(so `<`, `>`, `&` stay readable), and compares the checked-in file with a fresh
run in `go run .` mode, including `go_version`.

### Categories

| Category | Cases | Focus |
|---|---:|---|
| `text` | 22 | text nodes, literal `<`, doctype, actions, nil/missing |
| `attr` | 32 | quoted/unquoted values, attribute names, `style`, `on*` |
| `url` | 27 | scheme allowlist, normalization, relative/query/fragment, `urlquery` |
| `js` | 28 | JS strings/template literals/values/regexps, comments, `script type` |
| `css` | 19 | strings, values, `url(...)`, comments, `style` attributes |
| `meta` | 8 | `content="...url=..."`, `http-equiv=refresh` |
| `comment` | 8 | literal, action-bearing, unclosed and conditional comments |
| `rcdata` | 11 | `<textarea>` / `<title>` escaping and close-tag breakout |
| `srcset` | 5 | candidate splitting and URL filtering |
| `endcontext` | 11 | unfinished tag/attr/string/comment/regexp states |
| `branch` | 12 | `if`/`range`/`with` joins and `ErrBranchEnd`/`ErrAmbigContext` |
| `template` | 3 | named-template calls in text and URL contexts |

## Rust harness semantics

For every case the harness:

1. converts `data` to `Value`;
2. loads `template` with `TemplateKind::Html`;
3. renders and compares **exactly**: `expect.output` must be byte-identical, or
   `expect.error_code` must equal the crate's escape code.

There is no partial matching and no normalization. A case that is neither
listed in `KNOWN_GAPS` nor matching is a hard failure with the template,
expected value and actual value in the panic message.

`KNOWN_GAPS` is an exact, name-by-name table in
`crates/ferrobase-template/tests/context_vectors.rs`. Each entry pairs a case
name with the RFC 0005 §2.4 gap class (`G1`–`G20`, plus `G21` described below).
The table is deliberately strict in both directions:

- a mismatch that is **not** listed fails the suite;
- a listed case that starts matching also fails ("gap closed"), so P1/P2 must
  remove the entry rather than leave a stale suppression;
- a listed case that disappears from the corpus fails.

This is what makes P1/P2 progress measurable: fix a class, delete its entries,
and the default run still has zero fail. The `G21` class is an additional
measured gap not numbered in RFC 0005: the runtime URL-attribute allowlist is
narrower than Go's `attrTypeMap` (`archive`, `icon`, `classid`, `codebase`,
`longdesc`, `manifest`, `profile`, `usemap`, `xmlns`, `data-*`, ...).

### Escape-code wiring (for P1/P3)

`escape_code()` in the harness is the single integration point for Go-style
escape errors. Today it returns `None` because `TemplateError` has no
`EscapeCode`; consequently all 18 `error_code` cases are expected gaps. When
the escape pass adds `TemplateError::Escape { code, .. }` (P3 per RFC 0005 §5),
map the enum to the RFC names there and those cases become ordinary pass/fail
assertions. P1 can wire it earlier if it introduces the error type first.

## Using the corpus in P1/P2

- **P1 (context + transition).** Implement `Context`/`State`/`Delim`/`UrlPart`
  and the transition functions. This is what makes the static decisions behind
  `endcontext/*`, `branch/*`, `meta/*` and the RCDATA/script-type cases
  expressible; the cases themselves move to pass when P3 wires the pass into
  the tree. As each entry starts matching, delete it from `KNOWN_GAPS` (the
  harness fails with "gap closed" until you do).
- **P2 (escapers and tables).** Port `html.go`, `js.go`, `css.go`, `url.go`,
  `attr.go` and `attrTypeMap`. The `G12` table rows (`text/action-*`,
  `js/string-*`, `attr/event-*`, `rcdata/*-plus`) and `G21` URL-attribute rows
  are the byte-level targets. `text/action-missing-key` and the nil attribute
  rows track `stringify` semantics (`G20`). Re-run the strict harness after
  each table port to see exactly which rows flipped.
- **P3/P4.** Text rewriting (`G1`–`G4`), the escape pass, branch joins (`G6`) and
  named-template specialization (`G7`) turn the comment/text/end-context/branch
  cases green. Add new vectors to `cases.json` first, run `go run . -write`, and
  let the strict harness show the delta. During P1/P2, use the corpus as a
  fixed target rather than as a test to relax.

Do not weaken `expect` values to match Ferrobase. If Ferrobase and Go disagree,
the disagreement is either a gap entry (with a class) or a new vector that
exposes a previously unknown class.

## Adding a case

1. Append to `cases.json`:

   ```json
   {
     "name": "<category>/<short-slug>",
     "category": "<category>",
     "template": "…{{.X}}…",
     "data": { "X": "…" }
   }
   ```

   Use an existing category when possible; names are unique and stable because
   `KNOWN_GAPS` refers to them.

2. Regenerate and inspect the expectation:

   ```sh
   cd tools/context-vectors
   go run . -write
   git diff corpus.json
   ```

3. Run the harness. If the new case diverges, either it exposes a new gap worth
   a `KnownGap { name, class }` entry or it is a bug in the case. Run with
   `CONTEXT_VECTORS_STRICT=1` to see the exact expected/actual pair.

4. Commit `cases.json`, `corpus.json` and any harness/table change together.

Excluded on purpose (RFC 0005 §6): Go-only features Ferrobase deliberately does
not support — `break`/`continue`, `json.Marshaler`, typed nils, custom
`Stringer` values, methods/pointers, and `{{else with}}`/`{{else range}}`. The
crate's documented `Value::Html` pass-through is retained; cases where Go filters
`template.HTML` in URL/JS contexts are recorded as gap `G19`, not as a planned
behavior change.