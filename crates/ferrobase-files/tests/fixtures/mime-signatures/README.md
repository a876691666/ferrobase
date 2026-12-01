# W20 binary signature differential corpus

`corpus.jsonl.gz` is a gzipped JSON Lines file: one object per case with the
fields `name`, `b64` (the payload bytes) and `mime` (the exact string
`mimetype.Detect(bytes).String()` returns for it).

The corpus was generated from the Go oracle
`github.com/gabriel-vasile/mimetype v1.4.16` — the library PocketBase v0.42.3
uses for `filesystem.Upload` — so it pins the stored `Content-Type` for every
binary MIME type reachable through `mimetype`'s tree.

## What is covered

- 211 seed payloads whose Go detection is a **binary** type (every one of the
  157 binary nodes of `mimetype`'s tree, plus the `application/octet-stream`
  fallback).
- For every seed: the full payload, truncations at 0..40 plus representative
  larger lengths (48, 64, 128, 512, 520, 1024, 1152, 2048, ...), an appended
  zero byte, and one-byte `xor 0xff` mutations at offsets 0..31. That makes
  near-misses and truncated magic prefixes part of the regression surface.
- 6240 cases in total, producing 158 distinct expected MIME strings. 155 of
  them are the unique binary types behind the 157 tree nodes (a few nodes
  share a string, e.g. `.mdb`/`.accdb`); the other three are `text/plain`
  variants produced when a binary seed is truncated to zero/ASCII bytes.

Text/XML/JSON/CSV payloads are intentionally excluded: they are handled by the
ported `mimetype` text subtree and covered by `../mime/expected.json`.

## Regenerating

The corpus is generated with the Go oracle, then compressed:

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

`go.mod` needs `require github.com/gabriel-vasile/mimetype v1.4.16`. The variant
recipe is deterministic (seed order followed by the length/flip lists in the
test), so regenerating yields the same payloads.

The test `tests/mime_signature_corpus.rs` always replays the committed corpus.
When `MIMETYPE_ORACLE_BIN` points at the oracle binary, it additionally replays
the same corpus through Go and fails on any Ferrobase/Go divergence — that is
the gated differential check for future signature edits.
