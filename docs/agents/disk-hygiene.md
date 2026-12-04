# Disk hygiene (build artifacts and leaked test temp dirs)

Test iteration in this checkout leaks disk outside git. Left alone it grows
about **130G a day** on this machine. There is no wrapper script and no hook:
this page is the runbook an agent follows by hand — check, judge, delete, and
say what you removed.

Measured on this machine (2026-12):

| Symptom | Observed |
|---|---|
| `target/` grew from 55G to 207G in 26h | 204G of it under `target/debug` |
| orphan `*.rcgu.o` | 615,747 files, **93.4G** unique |
| `target/debug/incremental` | **41G → 61G** in one day |
| leaked test temp dirs | **130,714** dirs, **129.5G**, created in 26h |

## What leaks, and why

| Artifact | Cause | Cost of deleting |
|---|---|---|
| `target/debug/deps/*.rcgu.o` | rustc writes one codegen object per codegen unit and deletes it after linking. An interrupted build — Ctrl-C, a shell timeout, an agent killed mid-command — leaves them behind. They are never read again. | **zero** — rebuilt on demand |
| `target/debug/incremental/` | one session directory per crate per build; cargo keeps several generations | next build of that crate is slower |
| `$TMPDIR/ferrobase-*` | integration tests create a directory per test process (`ferrobase-api-collections-12345-…`). A test that panics, is killed, or never unwinds its `TempDir` leaves it behind. | zero |
| duplicate unit hashes | every `Cargo.toml`, `[profile]` or dependency change re-hashes all crates; cargo never GCs the old artifact set | zero, once deleted |

## Check before deleting

```bash
df -h /System/Volumes/Data
du -sh target target/debug/deps target/debug/incremental
find target/debug/deps -maxdepth 1 -name '*.rcgu.o' | wc -l
ls "${TMPDIR:-/tmp}" | grep -c '^ferrobase-'
pgrep -f 'cargo (build|test|check|clippy)'    # must be empty before you delete
```

`du` **over-reports the object files**: rustc hardlinks the same object under
many names, and `find -exec du {} +` splits into several invocations, so shared
inodes get counted again. Dedupe by inode if you are going to quote a number:

```bash
find target/debug/deps -maxdepth 1 -name '*.rcgu.o' -exec stat -f '%i %z' {} + \
  | awk '{ if (!seen[$1]++) s += $2 } END { printf "%.1fG\n", s/1073741824 }'
```

## When to act

Any one of these: data-volume free space below **200G**, `du -sh target` above
**80G**, or more than **5,000** `ferrobase-*` directories in `$TMPDIR`.

## What to delete

Work top-down and stop when the numbers are healthy again.

**1. Orphan codegen objects** — always safe, biggest win:

```bash
find target/debug/deps -maxdepth 1 -name '*.rcgu.o' -delete
```

**2. Leaked test temp dirs** — scope by age so a live run is untouched:

```bash
# inspect first: how many, how old, what names
ls -d "${TMPDIR:-/tmp}"/ferrobase-* 2>/dev/null | wc -l
ls -lt "${TMPDIR:-/tmp}" | grep '^d.*ferrobase-' | tail -3

# delete only directories untouched for an hour or more
find "${TMPDIR:-/tmp}" -maxdepth 1 -type d -name 'ferrobase-*' -mmin +60 -exec rm -rf {} +
```

**3. Incremental cache** — optional, only when you are done iterating on the
crates involved:

```bash
rm -rf target/debug/incremental
```

**4. Stale duplicate artifacts** — only with a deliberate decision: `cargo
clean` for the whole tree, and never as "just cleanup". It is a full rebuild.

## Never delete

- `target/debug/deps/*.rlib`, `*.rmeta`, `*.d` — cargo will not notice, and the
  next link fails in a confusing way.
- The whole `target/` directory unless you mean `cargo clean`.
- Anything under the oracle checkout (`../pocketbase`) — it has its own cache
  and is outside this repo's ownership.
- Any `ferrobase-*` directory **younger than an hour**, or anything at all while
  `cargo`/`rustc` is running: that is the live run's scratch space.

## Prevention — the part that matters

Deleting without fixing the cause just restarts the cycle:

1. **Give tests their own temp root.** Export `TMPDIR="$HOME/.cache/ferrobase-tmp"`
   for test runs, so the whole leak is one directory that can be dropped
   wholesale and never competes with the system temp dir.
2. **Cut debuginfo in dev.** The same tests produce 25–107MB binaries with full
   debug info:
   ```toml
   [profile.dev]
   debug = 1        # 0 is smaller still; 1 keeps line tables
   ```
3. **Sweep on a schedule.** `cargo install cargo-sweep`, then `cargo sweep -t 3`
   removes artifacts older than three days — exactly the hash-churn garbage
   above.
4. **Do not kill builds mid-flight.** Iterate with `cargo check -p <crate>` and
   let `cargo test` runs finish; a killed linker is what leaves `.rcgu.o`
   behind.
5. **Fix the leaking tests.** A test that calls `std::env::temp_dir()` instead
   of holding a `TempDir` guard is the actual defect; treat a large
   `$TMPDIR/ferrobase-*` population as a test bug, not only as an ops chore.

## Report it

After cleaning, state the before/after in one line — what you deleted and the
free space gained. A cleanup nobody can audit is indistinguishable from an
accidental `rm -rf`.