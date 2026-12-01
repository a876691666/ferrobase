# T11 — Align MIME detection with PocketBase

- **Status:** todo
- **Blocked by:** none
- **Blocks:** T15

## Context

mimetype v1.4.16 is replaced by infer + mime_guess. Exotic formats can store a different Content-Type, affecting .attrs and Content-Disposition.

## Scope

- Inventory PB supported formats and the current Ferrobase results.
- Align detection for at least the PB-supported image/audio/video/archive/text set; prefer a deterministic table or a port of the needed signatures.
- Add fixture tests comparing stored MIME and Content-Disposition for representative formats.

## Acceptance

- Fixtures for all PB-supported types match PB output.
- Documented deviations only for types outside the supported set.
- Upload tests green.

## Tests

- MIME fixture tests; file upload compat cases.

## Files

- `crates/ferrobase-files/src/mime.rs`
- `crates/ferrobase-api/src/files.rs`
- `tests/compat/*`
