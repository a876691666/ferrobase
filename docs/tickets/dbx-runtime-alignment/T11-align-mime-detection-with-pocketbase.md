# T11 — Align MIME detection with PocketBase

- **Status:** done (2026-12-01)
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

## Validation

- `cargo test -p ferrobase-files`: 112 lib + 5 deflate + 23 storage + 19 thumbnail/png
  + 2 fixture tests pass. New fixtures cover PNG, JPEG, GIF, WebP, PDF, ZIP,
  plain text, JSON and unknown binary, plus ZIP documents (docx/xlsx/pptx/odt/
  ods/odp/epub/jar/apk/kmz), the `mimetype` text subtree (svg/html/xml/xhtml/
  csv/tsv/rtf/vtt/vcard/icalendar/srt/ndjson/scripts) and the media aliases
  (`audio/wav`, `font/ttf`, `video/matroska`, APNG, Ogg, EOT, TTC, ...).
- `cargo test -p ferrobase-api`: 563 lib + 21 integration tests pass, including
  the new `files::tests::served_headers_use_pocketbase_mime_detection`, which
  asserts the stored `.attrs` content type and the served `Content-Type` /
  `Content-Disposition` pair for PNG, PDF, ZIP, DOCX, text, JSON and an unknown
  binary upload.
- `cargo test -p ferrobase-core`: 95 tests pass.
- `cargo fmt --all` applied.
- `cargo clippy -p ferrobase-files --all-targets -- -D warnings` and the same
  for `ferrobase-api`: no warnings in the touched files. Pre-existing
  `manual_div_ceil`/`needless_range_loop`/`excessive_precision` warnings in
  `deflate.rs`, `jpeg_decoder.rs` and `resample.rs` remain (new clippy 1.97
  lints, unrelated to T11).
- Behavioural result: the stored content type is now content-only, exactly like
  PocketBase (`mimetype.Detect(bytes).String()`); the filename extension and the
  client-declared multipart type no longer influence `.attrs`, S3 metadata or
  `Content-Disposition`. ZIP-backed documents are detected from archive entries.
  The per-format mapping table and the remaining deviations (infer-only types,
  OLE `msi`/`msg`/`pub`, XML sub-types/Netpbm/RFC 822/GEDCOM, extensionless
  PocketBase-only containers) are documented on
  `crates/ferrobase-files/src/mime.rs` (`detect_content_type`).

## Files

- `crates/ferrobase-files/src/mime.rs`
- `crates/ferrobase-files/src/storage.rs`
- `crates/ferrobase-files/tests/storage.rs`
- `crates/ferrobase-api/src/files.rs`
- `tests/compat/*` (no new case: the MIME fixtures are Rust-only, since the
  Node harness has no Go oracle to compare against)
