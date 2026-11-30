# ADR 0002 — No JavaScript hooks; compile-time Rust plugins only

## Status

Accepted (M0). Revisit only if a sandboxed hot-plug requirement appears.

## Context

PocketBase's `plugins/jsvm` embeds goja, loads `pb_hooks/*.js`, and exposes
`$app`, `$dbx`, `$template` and friends. Ferrobase explicitly does not need this
capability. Alternatives considered for hot-pluggable extensions:

| Option | Call overhead | Isolation | Hot reload | Cost |
|---|---|---|---|---|
| Compile-time Rust hooks | 0 | in-process | no | low |
| WASM component (wasmtime) | ~5–50 µs | sandbox | yes | medium |
| Native dylib (`abi_stable`) | ~0.1 µs | none | yes | medium |
| Sidecar (UDS/HTTP) | ~0.1–1 ms | process | yes | medium |

## Decision

v1 ships **compile-time Rust hooks only**:

```rust
pub trait Plugin: Send + Sync {
    fn name(&self) -> &'static str;
    fn register(&self, app: &mut App) -> Result<()> { Ok(()) }
}
```

`Hook<E>` keeps priority/tag/registration-order semantics and makes the chain
explicit (first error aborts). `ferrobase-plugin-api` isolates `HookKind`,
`Expr` and `ABI_VERSION` so a future WASM host can be added without changing
core semantics.

`--hooksDir` is rejected with an explicit error; `pb_hooks/` is ignored.

## Consequences

- Extension code requires rebuilding the binary.
- No goja dependency, no JS security surface, smaller binary.
- The admin UI remains JavaScript: it is a browser asset, not a server hook
  runtime.