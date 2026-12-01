# W20 MIME fixture corpus

`expected.json` is the `Content-Type` PocketBase v0.42.3 stores for each
payload file. PocketBase stores `mimetype.Detect(content).String()` in the
`<filename>.attrs` sidecar, so the values were captured with the Go oracle
library `github.com/gabriel-vasile/mimetype v1.4.16` (the version pinned by
`go.mod` at PocketBase `022d53e`).

The payloads are small synthetic headers, not real documents, except where a
container needs enough structure to be recognized (EPUB/ODF-style ZIP entries,
OLE2 directory sectors). They exist to pin the exact signature checks; the
hand-ported OLE2/XML/JSON/Netpbm logic was additionally cross-checked against
the library's own `testdata/` Office files, which are not committed here.

## Regenerating

```sh
node tools/compat/gen-mime-fixtures.mjs
```

The script only writes the payload bytes. `expected.json` must be refreshed
from the Go oracle separately (a tiny `mimetype.Detect` program over this
directory); it is committed so CI does not need Go.

## Coverage

See `corpus_covers_the_documented_exotic_formats` in
`crates/ferrobase-files/tests/mime_parity.rs` for the groups W20 requires:

- formats `infer` knows but `mimetype` does not (they must fall back to
  `application/octet-stream` unless text detection applies);
- formats where the two libraries spell the same type differently (CR2 is
  matched by `mimetype`'s broader TIFF signature, Unix `ar` is
  `application/x-archive`, OpenRaster is a ZIP, Ogg Opus is `audio/ogg`);
- OLE2 subtypes (MSI/Outlook/Publisher/Word/Excel/PowerPoint + generic OLE),
  including the `SummaryInformation` `NameOfApplication` fallback (short and
  long property streams, `DocumentSummaryInformation`, the root-name scan and
  the present-but-unrecognized short-circuit);
- the `mimetype` XML and JSON subtrees, Netpbm, RFC 822 and GEDCOM;
- representative anchors (PNG, PDF, ZIP, text, plain JSON).