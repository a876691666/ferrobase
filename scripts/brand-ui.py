#!/usr/bin/env python3
"""Rebrand the vendored PocketBase dashboard for Ferrobase.

The dashboard is a pre-built Vite bundle (no Svelte sources in this repo), so
branding is applied as a deterministic rewrite of the shipped HTML/JS strings.
Technical compatibility identifiers are rewritten too, except where doing so
would silently change persisted state: `pocketbase_auth` becomes
`ferrobase_auth` and existing sessions are intentionally not migrated.

Run from the repository root after refreshing `crates/ferrobase-ui/assets/ui`
from upstream:

    python3 scripts/brand-ui.py
"""

from __future__ import annotations

import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
UI = ROOT / "crates/ferrobase-ui/assets/ui"

# The project publishes only a static GitHub Pages site; there is no hosted
# demo and no custom domain. Keep these in sync with docs/branding.md.
SITE = "https://a876691666.github.io/ferrobase"
DOCS = f"{SITE}/docs/"
RELEASES = "https://github.com/a876691666/ferrobase/releases"

# Dashboard deep links point at anchors on the single static docs page. The
# upstream paths and the old ferrobase.dev paths are both mapped, so the
# script is idempotent and can also migrate an already-branded bundle.
PATH_MAP = {
    "/dart-sdk": f"{DOCS}#dart-sdk",
    "/js-sdk#auto-cancellation": f"{DOCS}#auto-cancellation",
    "/js-sdk": f"{DOCS}#js-sdk",
    "/releases": RELEASES,
    "/docs/api-realtime/": f"{DOCS}#realtime",
    "/docs/api-rules-and-filters": f"{DOCS}#rules",
    "/docs/authentication#authenticate-with-oauth2": f"{DOCS}#oauth2",
    "/docs/authentication#multi-factor-authentication": f"{DOCS}#mfa",
    "/docs/authentication/#oauth2-integration.": f"{DOCS}#oauth2",
    "/docs/collections/#fields": f"{DOCS}#collections",
    "/docs/files-handling#protected-files": f"{DOCS}#protected-files",
    "/docs/files-handling": f"{DOCS}#files",
    "/docs/go-jobs-scheduling/": f"{DOCS}#jobs",
    "/docs/go-migrations/": f"{DOCS}#migrations",
    "/docs/going-to-production/#limit-superusers-to-specific-ipssubnets": f"{DOCS}#limit-superusers",
    "/docs/js-jobs-scheduling/": f"{DOCS}#jobs",
    "/docs/js-migrations/": f"{DOCS}#migrations",
    "/docs": DOCS,
}


def rewrite_urls(text: str) -> str:
    for host in ("https://ferrobase.dev", "https://pocketbase.io"):
        for old_path, new_url in PATH_MAP.items():
            text = text.replace(host + old_path, new_url)
        text = text.replace(host, SITE)
    return text.replace("https://ganigeorgiev.com/pocketbase", SITE)


def rewrite(path: pathlib.Path) -> bool:
    text = path.read_text(encoding="utf-8")
    original = text
    # Longest/most specific first, before the generic lowercase rename.
    text = rewrite_urls(text)
    text = text.replace("PocketBase", "Ferrobase")
    text = text.replace("pocketbase", "ferrobase")
    if text != original:
        path.write_text(text, encoding="utf-8")
        return True
    return False


def main() -> int:
    changed = 0
    for path in sorted(UI.rglob("*")):
        if path.is_file() and path.suffix in {".html", ".js", ".css", ".json", ".svg"}:
            changed += rewrite(path)
    print(f"rebranded {changed} file(s) under {UI}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
