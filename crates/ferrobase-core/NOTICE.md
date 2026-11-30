# Third-party notice — embedded `types.d.ts`

`assets/types.d.ts` is a **verbatim copy** of PocketBase's pregenerated
TypeScript declarations, which PocketBase's `jsvm` plugin writes to
`pb_data/types.d.ts` on every bootstrap and therefore includes in backup
archives.

| | |
|---|---|
| Project | [PocketBase](https://github.com/pocketbase/pocketbase) |
| Version | v0.42.3 (`022d53e`) |
| Upstream path | `plugins/jsvm/internal/types/generated/types.d.ts` |
| Copied | 2026-11-30 |
| Bytes | 815,897 |
| SHA-256 | `3348267577e3af200efc31f6d0a1fffcbb4082aa8e8bc56e2eba6a913284cc90` |

The file is not edited by hand. Its first line (`// <unix timestamp>`) is part
of the upstream artifact; [`crate::types_decl::refresh`] compares that line to
decide whether the on-disk copy is current, exactly like Go's
`refreshTypesFile`.

## PocketBase

The MIT License (MIT)
Copyright (c) 2022 - present, Gani Georgiev

Permission is hereby granted, free of charge, to any person obtaining a copy of this software
and associated documentation files (the "Software"), to deal in the Software without restriction,
including without limitation the rights to use, copy, modify, merge, publish, distribute,
sublicense, and/or sell copies of the Software, and to permit persons to whom the Software
is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or
substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING
BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.