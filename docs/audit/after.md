# Post-audit verification (interim)

Independent probes, not the curated compat suite.

| Check | Before | Current |
|---|---:|---:|
| Integrity audit probe matrix (92 cross-module probes) | 69/92 | **92/92** |
| Records audit probe matrix (311 probes) | 221/311 | **276/311** |
| Compat suite | 140/140 | **174/174** |
| View-collection file downloads | blocker (404) | fixed (GET/HEAD/Range/304/thumb/protected) |
| Go boots a Ferrobase `pb_data` | blocker | fixed, incl. backup restore (`scripts/compat/go_boot_rust_dir.sh`) |
| `tokenKey` rotation / realtime auth detach | blocker | fixed |
| Password/collection validation + query defaults | multiple | fixed for audited defects |
| Upload bodies/cleanup/public dir | multiple | fixed for audited defects |
| Back-relation expand, view field cloning | blockers | fixed |

Remaining records-audit diffs are mostly exact error-message/envelope details,
collection default order, view-collection filter semantics, `expand` key
presence on invalid paths, and empty multipart filenames. Auth and admin
settings fixes were still in progress when this file was written.

The pre-fix independent score was **60–65/100**; do not quote 93–94.
