# ADR 0007 — No runtime hook scripting; the compile-time boundary stays

## Status

Accepted (2026-12-02). Product decision: the extension authoring model does not
change. WASM is recorded as a future opt-in feature that needs its own spec, not
as committed work. This ADR is item **W12** of `.scratch/hook-dx/SPEC.md` and
does not reopen ADR 0002 or ADR 0005.

## Context

PocketBase lets a project change hook behaviour without compiling anything.
`plugins/jsvm` embeds the goja interpreter, loads `pb_hooks/*.js` at runtime
(`plugins/jsvm/jsvm.go`: `registerHooks` reads the hooks directory, runs each
entry file in a loader VM, and the `onRecordCreate(...)`-style bindings attach
the JS callbacks to the app's hook structs), executes each callback on a pool of
goja runtimes (`plugins/jsvm/pool.go`), and with `HooksWatch` watches the
directory with fsnotify and restarts the app when a hook file changes. The hook
slots the callbacks attach to are the `onRecord*`/`onModel*`/`on*` fields on
`core/base.go`'s app. The workflow is: edit a file, the process restarts, the
new handler runs. There is no build step and no Rust in the loop.

Ferrobase has the same hook *surface* and none of that *host*:

- PocketBase v0.42.3 exposes 88 runtime hooks, all wired as typed Rust hooks
  across 88 `AppHooks` slots plus the host-only `OnServe` on `ServerBuilder`.
  The inventory is in [`docs/generated/hooks.md`](../generated/hooks.md); the
  closure record is `.scratch/hook-parity/SPEC.md`.
- `ferrobase-plugin-api::HookKind` enumerates the same set additively under
  `ABI_VERSION = 3`, as 89 kinds: every `AppHooks` slot plus
  `HookKind::Serve`, which has no slot (`is_bound` returns `false` for it)
  ([`crates/ferrobase-plugin-api/src/lib.rs`](../../crates/ferrobase-plugin-api/src/lib.rs)).
- Extension code is a Rust `Plugin` implementation registered with
  `App::use_plugin`, or a direct `App::hooks_mut()` registration
  ([`crates/ferrobase-core/src/app.rs`](../../crates/ferrobase-core/src/app.rs)).
  `--hooksDir` is rejected with an explicit error
  ([`crates/ferrobase-cli/src/main.rs`](../../crates/ferrobase-cli/src/main.rs)).

The 88/88 parity means the gap here is not "which events can be observed" — it
is "who writes the handler and when is it compiled". PocketBase's answer is a
script host; Ferrobase's is a build. That is the product boundary already
recorded in [ADR 0002](0002-no-js-compile-time-plugins.md) (no JS hooks, no
goja) and [ADR 0005](0005-no-js-migrations.md) (no JS migrations, no runner),
and [ADR 0006](0006-dbx-query-layer.md) point 8 restates it for the data layer.
The hook-DX work (W1–W11 in `.scratch/hook-dx/SPEC.md`) closed the ergonomic and
semantic distance inside that boundary — `HandlerId`/`unbind`, `e.App`,
`skip_send`, response override, tx handle — and W12 is the one item that cannot
be closed inside it. This ADR records what replacing it would cost.

## Options

All four are authoring-model options for **server hooks**. None of them is
implemented by this ADR, and none of them changes the 88 wired hooks.

| Option | What the user edits | Hot reload | Cost | Risk |
|---|---|---|---|---|
| A. wasmtime plugin host | a WASM module in any language | yes (reload module) | L | high |
| B. embedded script (rhai/lua) | a script file | yes (reload file) | M | medium |
| C. compile-time boundary (status quo) | Rust, then rebuild | no | 0 | low |
| D. code generator (optional) | a declarative config | no (still compiles) | M | low |

### A — wasmtime plugin host

Run user hooks as WASM components in an in-process `wasmtime` instance. This
requires designing a host ABI, not just calling `wasmtime::Linker`:

- **Hook registration ABI**: how a module announces "I handle `RecordCreate`
  with priority -99 and tag `x`", so `AppHooks::is_bound`/`bound_kinds` can
  still report the taken slots.
- **Payload serialization**: every event payload would cross the boundary —
  record maps, collection schemas, settings, request metadata, staged file
  metadata and bytes, query handles, `ApiError` values. The current payloads
  are typed Rust structs that borrow app state; a wire form needs an encoding
  (and a decision for each W4/W10/W11 handle that is currently a live Rust
  reference).
- **Write-back**: mutations must return to the host — changed record fields,
  rewritten query, `skip_send`, overridden response body. That is the W4/W9/W10
  semantics expressed as data instead of `&mut`.
- **Errors, timeouts, sandbox**: map component errors to the existing HTTP
  envelope, plus epoch interruption/fuel and a memory cap, or one bad hook hangs
  the event loop. No ambient DB: every capability becomes an explicit host call.
- **Per-event cost**: the ADR 0002 estimate is ~5–50 µs per crossing; every one
  of the 88 events pays it, including the hot record paths.

Cost **L**. The dominant risk is ABI versioning: `HookKind` is already at
`ABI_VERSION = 3`, and W2–W11 added fields (app handle, mutable query, response
slot, tx handle) that would each become a versioned wire field. A byte-level
contract freezes payload shapes that the Rust side still wants to change, and a
wrong early ABI is expensive to unwind. Secondary risks: WASI/component-model
churn, binary size, plugin distribution and signing, and losing Rust-native
ergonomics (no borrow checker, no typed payloads, weak debugging).

### B — embedded script (rhai or lua)

Interpret hooks inside the host with a thin binding layer: no serialization
boundary, script values map onto `Value`/`Map`, and a `HookKind`-shaped registry
exposes the same 88 events. Reloading a script file gives hot reload without
WASM.

Cost **M**, but the surface is wide: 88 event types times their payload fields,
plus the host functions a hook actually needs (settings, collections, db,
mailer). Dynamic typing means no compile-time check — a typo in a field name
fails at request time, not at build time — and the debugging story is a script
interpreter inside a Rust process. Re-entrancy is the structural problem: a hook
runs while the pipeline holds mutable app/record state, and a script that calls
back into the app needs the same guards W11 had to document for transactions.
Best suited to small predicates and mapping glue, not to the full hook set.

Risk **medium**: no compile-time checking, a second runtime to secure and keep
alive, and a large API surface that must track every future `HookKind` change.

### C — keep the compile-time boundary

Change nothing. A hook is a Rust function bound during bootstrap through the
`Plugin` trait (`App::use_plugin`) or `App::hooks_mut()`; routes go through
`ServerBuilder::on_serve` / `RoutePlugin`. Changing a hook means `cargo build`
plus a restart — the same operational shape as any other binary change, with
`cargo feature` as the switch for optional behaviour.

Cost **0** — the machinery exists and is tested. The tradeoff is exactly the
missing PB workflow: no file drop into a running image, no restart-on-save, and
an operator cannot add a hook without a toolchain. That cost is already priced
into ADR 0002/0005 and into the "not a PB feature gap" framing of the parity
docs; this ADR keeps that framing explicit rather than leaving it implicit.

### D — code generator (optional, not runtime)

Generate a Rust hook crate from a declarative config (event name, priority,
tag, body skeleton), then compile it. This removes `Plugin` boilerplate and
makes the 88 kinds discoverable, but it does **not** move the boundary: the
output is still compiled Rust. Cost **M** (template, config schema, generated
code that must stay clippy-clean and drift-free). It is a possible answer to
"writing Rust hooks is tedious", not to "why can't I edit a hook in
production", so it does not substitute for A or B.

## Decision

1. **Adopt C as the default and only supported authoring path.** Ferrobase hooks
   are Rust compiled into the binary. The 88/88 hook surface is complete; the
   difference from PocketBase is the extension authoring and loading model,
   which is a **product boundary, not a missing feature** (ADR 0002/0005).
2. **Keep A as a future, opt-in feature — spec first.** No implementation is
   scheduled. If a concrete user need appears, a new spec must define the host
   ABI, payload encoding and versioning, capability model, resource limits and
   distribution before any code. The `ferrobase-plugin-api` crate — `HookKind`
   plus `ABI_VERSION` — is the deliberate seam that keeps A addable without
   changing core hook semantics; that is what the crate is for.
3. **B is not adopted.** For the full 88-hook surface the cost is a second
   runtime plus an 88-event dynamic API, and the guarantee it removes
   (compile-time checked payloads) is the main reason hooks are Rust.
4. **D is not adopted.** It reduces boilerplate but stays compile-time, so it
   answers none of the hot-reload motivation; revisit only if `Plugin` plumbing
   proves to be a real adoption barrier.
5. **Wording rule for docs and README:** "Ferrobase does not run JavaScript
   hooks; hooks are Rust compiled into the binary and `pb_hooks/` is ignored" —
   never "hooks are missing". Migration guidance is the ADR 0005-style one-time
   port: rewrite `pb_hooks/*.js` as a `Plugin`/`hooks_mut()` registration, then
   rebuild.

## Consequences

- No script host in the binary: no goja, no interpreter, no WASM runtime, no JS
  security surface, no sandbox-escape class of bugs. Hook errors stay typed Rust
  errors mapped to the HTTP envelope documented in
  [`docs/REMAINING_ALIGNMENT.md`](../REMAINING_ALIGNMENT.md) under "Hook parity
  — 88/88 closed".
- Shipping a hook change requires a rebuild and a restart; deploying hooks is
  deploying a binary, with no `HooksWatch` equivalent. This is the accepted
  operational cost, consistent with ADR 0002 and ADR 0005.
- PocketBase users have a one-time port, not a drop-in path. The port is
  mechanical for most hooks (same event names, same priority/tag semantics) but
  it is manual, and it is the same shape of obligation as the migrations port.
- If A is ever built it ships opt-in, with a versioned host ABI; the existing
  `HookKind` variants remain the canonical event names, and `ABI_VERSION` gains
  a host-facing meaning rather than being re-derived.
- The hook-DX surface (`event.next()` chains, response override, request
  context and the transaction-bound app) is hook DX, not scripting: it makes
  Rust handlers behave like PB handlers, and none of it becomes easier or harder
  because of this decision.
- No new hook work follows from this ADR. The hook residual table in
  `docs/REMAINING_ALIGNMENT.md` stays as it is; this ADR is referenced from the
  hook-DX spec, not merged into that table.

## References

- [ADR 0002 — No JavaScript hooks; compile-time Rust plugins only](0002-no-js-compile-time-plugins.md)
- [ADR 0005 — No JavaScript migrations, no migration runner](0005-no-js-migrations.md)
- [ADR 0006 — A shared dbx-style query layer](0006-dbx-query-layer.md) (point 8
  keeps the no-JS boundary)
- [Hook parity record](../REMAINING_ALIGNMENT.md) — "Hook parity — 88/88 closed"
- [Generated hook inventory](../generated/hooks.md) — the 88 hooks
- [Architecture](../architecture.md) — hook pipeline and extension points
- `.scratch/hook-dx/SPEC.md` — W12 (source of this decision), plus W9–W11
- `.scratch/hook-parity/SPEC.md` — 88/88 coverage and accepted residuals
- PocketBase v0.42.3 sources (factual basis): `plugins/jsvm/jsvm.go`
  (`registerHooks`, `HooksWatch`/`watchHooks`), `plugins/jsvm/binds.go`
  (`BindCore` and the binding surface), `plugins/jsvm/pool.go` (goja executor
  pool), `core/base.go` (the `onModel*`/`onRecord*` hook fields that JS binds
  to)
- Ferrobase sources: `crates/ferrobase-plugin-api/src/lib.rs` (`HookKind`,
  `ABI_VERSION`), `crates/ferrobase-core/src/app.rs` (`Plugin`,
  `hooks`/`hooks_mut`), `crates/ferrobase-cli/src/main.rs` (`--hooksDir`
  rejection)