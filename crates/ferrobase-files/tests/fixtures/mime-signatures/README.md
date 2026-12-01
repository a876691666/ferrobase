# W20 signature differential corpus (binary and text)

The two files in this directory are gzipped JSON Lines corpora: one object per
case with the fields `name`, `b64` (the payload bytes) and `mime` (the exact
string `mimetype.Detect(bytes).String()` returns for it).

They were generated from the Go oracle
`github.com/gabriel-vasile/mimetype v1.4.16` — the library PocketBase v0.42.3
uses for `filesystem.Upload` — so they pin the stored `Content-Type` for every
type reachable through `mimetype`'s tree, including truncated and mutated
payloads.

| File | Subtree | Cases | Distinct types |
| --- | --- | --- | --- |
| `corpus.jsonl.gz` | binary signatures | 6242 | 158 |
| `text-corpus.jsonl.gz` | text subtree (JSON/NDJSON, CSV/TSV, HTML/XML charset, shebang, ...) | 3148 | 58 |

## What is covered

### `corpus.jsonl.gz` — binary signatures

- 209 seed payloads whose Go detection is a **binary** type: 191 seeds from
  `mimetype`'s own `testcases` table, plus 18 extra payloads for binary tree
  nodes that table does not exercise directly. Together they cover every one of
  the 157 binary nodes of `mimetype`'s tree plus the `application/octet-stream`
  fallback.
- 6242 cases in total. 155 distinct strings are the unique binary types behind
  the 157 tree nodes (a few nodes share a string, e.g. `.mdb`/`.accdb`); the
  other three are `text/plain` variants produced when a binary seed is
  truncated to zero/ASCII bytes. The last two cases are hand-added regression
  payloads (see below).

### `text-corpus.jsonl.gz` — text subtree

- The 87 seeds from `mimetype`'s `testcases` table whose full payload is
  detected through the text subtree (JSON/NDJSON, GeoJSON/glTF/CycloneDX,
  CSV/TSV, HTML/XML and the XML sub-types, SVG, shebang scripts, RFC 822,
  GEDCOM, ...). Two of them (`174-a json array spread on multiple lines...`
  and `222-rpm`) replicate an earlier seed's payload byte-for-byte in every
  variant, so they contribute no unique cases: 85 seeds / 3148 cases remain.
- This is the text half of the W20 exploratory run (278 seeds, 8486 cases:
  5338 from binary seeds + 3148 from text seeds). The binary half of that run
  is a subset of `corpus.jsonl.gz`, which additionally contains the 18 extra
  binary payloads above.

### Hand-added regression cases

`regression|ole-ppt-wide-marker-shift|full` (expected
`application/x-ole-storage`) reproduces a Rust-only over-match found by
randomized differential fuzzing: `mimetype`'s testcase `cdf-ppt` payload with
the four bytes `<!--` inserted at offset 105 (so the CDF directory/FAT pointers
become stale and Go's CDF parser degrades to `CDFTypeGeneric`). Go's
`magic.Ppt` then falls back to searching for the byte literal
`P\x00o\x00w\x00e\x00r\x00P\x00o\x00i\x00n\x00t\x00 D\x00o\x00c\x00u\x00m\x00e\x00n\x00t`,
which is *not* UTF-16LE (`\x00` between the space and `D` is missing), so a
well-formed wide `PowerPoint Document` stream is not matched and the type stays
`application/x-ole-storage`. The Rust port had used the well-formed encoding and
reported `application/vnd.ms-powerpoint`. Both directions are also pinned by
`ole_ppt_wide_marker_matches_go_literal_not_utf16` in `src/mime.rs`.

`regression|ole-empty-sat-installer|full` (expected
`application/x-ole-storage`) came out of a focused OLE fuzz round after that
fix: a mutated `cdf-ppt` header whose first FAT sector id is negative, so Go's
`computeSATLen` yields zero SAT entries and `readLong` refuses to read the
directory chain at all. The Rust chain reader used to read the first sector
before consulting the FAT, found a directory entry whose root CLSID is the
Microsoft Installer one, and reported `application/x-ms-installer`. The chain
reader now requires `sector_id < fat.len()` before reading a sector, matching
Go's `satLen` guard (see `ole_chain_requires_a_sat_entry` in `src/mime.rs`).

### Variant recipe (both corpora)

For every seed, in seed order:

1. the full payload;
2. truncations at the lengths below that are shorter than the payload;
3. the payload with one appended `0x00`;
4. one-byte `xor 0xff` mutations at offsets `0..min(31, len - 1)`.

The truncation lengths are

```
0 1 2 3 4 5 6 7 8 9 10 11 12 14 16 18 20 22 24 26 28 30 32 34 36 40
44 48 52 56 60 64 68 72 80 96 100 112 120 128 132 140 148 160 192
224 256 300 384 512 520 560 640 768 1024 1152 1200 1536 2048
```

The same payload can be produced by several seeds (for example, the short zero
prefixes of different binary formats, or the shared `<!-- ... -->` prefix of
the HTML/SVG comment seeds). The generator keeps the **first occurrence** in
the run and drops later duplicates, which is why different seeds expose
different subsets of the truncation list.

## Regenerating

The corpora are generated with the Go oracle, then compressed deterministically
(`gzip -n -9`):

```sh
go build -o oracle ./mimeoracle   # see the oracle program below
./oracle < cases.jsonl > corpus.jsonl
gzip -n -9 corpus.jsonl
```

The oracle program reads JSON Lines with a `b64` field and writes the same
object with the detected `mime` field:

```go
package main

import (
	"bufio"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"os"

	"github.com/gabriel-vasile/mimetype"
)

func main() {
	in := bufio.NewScanner(os.Stdin)
	in.Buffer(make([]byte, 1<<20), 1<<20)
	out := bufio.NewWriter(os.Stdout)
	defer out.Flush()
	for in.Scan() {
		var r map[string]string
		if err := json.Unmarshal(in.Bytes(), &r); err != nil {
			panic(err)
		}
		b, err := base64.StdEncoding.DecodeString(r["b64"])
		if err != nil {
			panic(err)
		}
		r["mime"] = mimetype.Detect(b).String()
		line, _ := json.Marshal(r)
		fmt.Fprintln(out, string(line))
	}
}
```

`go.mod` needs `require github.com/gabriel-vasile/mimetype v1.4.16`.

The seed payloads come from `mimetype`'s own `testcases` table
(`mimetype_test.go`) plus the files it loads with `fromDisk` from `testdata/`.
A tiny in-package test dumps each `testcase` as
`{"name": fmt.Sprintf("%03d-%s", i, tc.name), "b64": ..., "mime": ...}` in table
order; the 18 extra binary payloads were added after the last table entry. The
variant recipe above is deterministic, so regenerating yields the same
payloads in the same order.

## Differential checks

The test `tests/mime_signature_corpus.rs` always replays both committed
corpora. When `MIMETYPE_ORACLE_BIN` points at the oracle binary, it additionally
replays both through Go and fails on any Ferrobase/Go divergence — that is the
gated differential check for future signature edits.