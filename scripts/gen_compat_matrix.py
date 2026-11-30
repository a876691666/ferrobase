#!/usr/bin/env python3
"""Generate Ferrobase's Go-derived compatibility checklists.

The Go source tree is the source of truth for the public contract. This script
extracts the parts that are easy to drift on (App methods, hooks, field types,
settings keys, models and route registrations) so every milestone can tick them
off instead of relying on memory.

Usage:
    python3 scripts/gen_compat_matrix.py
    python3 scripts/gen_compat_matrix.py --go-root ../pocketbase --out docs/generated
"""

from __future__ import annotations

import argparse
import re
from pathlib import Path

EXPECTED_APP_METHODS = 199
EXPECTED_HOOKS = 88


def parse_interface_methods(path: Path, interface: str) -> list[str]:
    """Returns the method names declared in a Go interface."""
    text = path.read_text(encoding="utf-8")
    match = re.search(rf"type\s+{re.escape(interface)}\s+interface\s*\{{", text)
    if not match:
        raise SystemExit(f"interface {interface} not found in {path}")

    body = text[match.end() :]
    depth = 1
    methods: list[str] = []

    for line in body.splitlines():
        stripped = line.strip()
        if depth == 1 and stripped == "}":
            break

        method = re.match(r"^([A-Z][A-Za-z0-9_]*)\s*\(", stripped)
        if method:
            methods.append(method.group(1))

        depth += line.count("{") - line.count("}")
        if depth <= 0:
            break

    return methods


def parse_field_types(core_dir: Path) -> list[str]:
    names = []
    for path in sorted(core_dir.glob("field_*.go")):
        if path.name.endswith("_test.go") or path.stem == "field":
            continue
        names.append(path.stem.removeprefix("field_"))
    return names


def parse_models(core_dir: Path) -> list[str]:
    names = set()
    for path in sorted(core_dir.glob("*_model*.go")):
        if path.name.endswith("_test.go"):
            continue
        names.add(path.name)
    return sorted(names)


def parse_settings_keys(path: Path) -> list[tuple[str, str]]:
    """Extracts top-level JSON keys from the embedded `settings` struct."""
    text = path.read_text(encoding="utf-8")
    match = re.search(r"type\s+settings\s+struct\s*\{", text)
    if not match:
        return []

    body = text[match.end() :]
    depth = 1
    keys: list[tuple[str, str]] = []
    for line in body.splitlines():
        stripped = line.strip()
        if depth == 1 and stripped == "}":
            break
        field = re.match(
            r"^([A-Z][A-Za-z0-9_]*)\s+([A-Za-z0-9_\[\]\*\.]+)\s+`[^`]*json:\"([^\"]+)\"",
            stripped,
        )
        if field:
            keys.append((field.group(1), field.group(3)))
        depth += line.count("{") - line.count("}")
        if depth <= 0:
            break
    return keys


def parse_routes(apis_dir: Path) -> list[tuple[str, str, str]]:
    """Best-effort extraction of route registrations from the Go API files.

    The Go router groups are dynamic, but the registration style is regular
    enough (`x := rg.Group("/...")`, then `x.GET("...")`) to recover the full
    path for the curl-level compatibility suite. It is intentionally a
    checklist generator, not a replacement for the differential tests.
    """
    routes: set[tuple[str, str, str]] = set()

    for path in sorted(apis_dir.glob("*.go")):
        if path.name.endswith("_test.go"):
            continue

        prefixes: dict[str, str] = {}
        for lineno, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
            if re.match(r"^func\s+", line):
                prefixes = {"rg": "/api"}

            group = re.search(r"(\w+)\s*:?=\s*(\w+)\.Group\(\"([^\"]*)\"\)", line)
            if group:
                var, base, suffix = group.groups()
                prefixes[var] = (prefixes.get(base, "") + suffix).rstrip("/")

            route = re.search(r"(\w+)\.(GET|POST|PATCH|PUT|DELETE)\(\"([^\"]*)\"", line)
            if route:
                var, method, suffix = route.groups()
                full = f"{prefixes.get(var, '')}{suffix}" or "/"
                routes.add((full, method, f"{path.name}:{lineno}"))

    return sorted(routes, key=lambda item: (item[0], item[1]))


def write(path: Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    print(f"wrote {path}")


def render_methods(methods: list[str]) -> str:
    lines = [
        "# App interface checklist",
        "",
        "Generated from `core/app.go` (interface `App`) by",
        "`scripts/gen_compat_matrix.py`. Tick a row when the Rust equivalent is",
        "implemented and covered by a differential test.",
        "",
        f"Total: **{len(methods)}** methods.",
        "",
        "| # | Go method | Kind | Rust status |",
        "|---:|---|---|---|",
    ]
    for index, name in enumerate(methods, 1):
        kind = "hook" if name.startswith("On") else "method"
        lines.append(f"| {index} | `{name}` | {kind} | ☐ TODO |")
    lines.append("")
    return "\n".join(lines)


def render_hooks(methods: list[str]) -> str:
    hooks = [name for name in methods if name.startswith("On")]
    lines = [
        "# Hook checklist",
        "",
        "Generated from the `On*` methods of `core/app.go`.",
        "",
        f"Total: **{len(hooks)}** hooks. Ferrobase keeps the observable hook",
        "semantics as typed Rust hooks and drops the goja/JS variants.",
        "",
        "| # | Go hook | Ferrobase decision | Status |",
        "|---:|---|---|---|",
    ]
    for index, name in enumerate(hooks, 1):
        lines.append(f"| {index} | `{name}` | typed Rust hook | ☐ TODO |")
    lines.append("")
    return "\n".join(lines)


def render_fields(fields: list[str]) -> str:
    lines = [
        "# Field type checklist",
        "",
        "Generated from `core/field_*.go`.",
        "",
        f"Total: **{len(fields)}** field types.",
        "",
        "| # | Go field type | Rust status |",
        "|---:|---|---|",
    ]
    for index, name in enumerate(fields, 1):
        lines.append(f"| {index} | `{name}` | ☐ TODO |")
    lines.append("")
    return "\n".join(lines)


def render_settings(keys: list[tuple[str, str]]) -> str:
    lines = [
        "# Settings checklist",
        "",
        "Top-level keys of the JSON object stored in `_params` under `settings`.",
        "",
        "| # | Go field | JSON key | Rust status |",
        "|---:|---|---|---|",
    ]
    for index, (field, key) in enumerate(keys, 1):
        lines.append(f"| {index} | `{field}` | `{key}` | ☐ TODO |")
    lines.append("")
    return "\n".join(lines)


def render_models(models: list[str]) -> str:
    lines = [
        "# Model inventory",
        "",
        "Generated from `core/*_model*.go` (excluding tests).",
        "",
        "| # | Go file | Rust status |",
        "|---:|---|---|",
    ]
    for index, name in enumerate(models, 1):
        lines.append(f"| {index} | `{name}` | ☐ TODO |")
    lines.append("")
    return "\n".join(lines)


def render_routes(routes: list[tuple[str, str, str]]) -> str:
    lines = [
        "# HTTP route inventory",
        "",
        "Best-effort extraction from `apis/*.go`. Paths use PocketBase's",
        "`{param}` placeholders; the Go source location is included for review.",
        "",
        f"Total: **{len(routes)}** registrations.",
        "",
        "| # | Method | Path | Go source | Rust status |",
        "|---:|---|---|---|---|",
    ]
    for index, (path, method, source) in enumerate(routes, 1):
        lines.append(f"| {index} | `{method}` | `{path}` | `{source}` | ☐ TODO |")
    lines.append("")
    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--go-root",
        type=Path,
        default=Path("../pocketbase"),
        help="PocketBase Go source root (default: ../pocketbase)",
    )
    parser.add_argument(
        "--out",
        type=Path,
        default=Path("docs/generated"),
        help="output directory (default: docs/generated)",
    )
    args = parser.parse_args()

    go_root: Path = args.go_root.resolve()
    core_dir = go_root / "core"
    apis_dir = go_root / "apis"
    if not core_dir.is_dir() or not apis_dir.is_dir():
        raise SystemExit(f"not a PocketBase source tree: {go_root}")

    methods = parse_interface_methods(core_dir / "app.go", "App")
    hooks = [name for name in methods if name.startswith("On")]
    fields = parse_field_types(core_dir)
    models = parse_models(core_dir)
    settings = parse_settings_keys(core_dir / "settings_model.go")
    routes = parse_routes(apis_dir)

    print(f"App methods: {len(methods)} (expected {EXPECTED_APP_METHODS})")
    print(f"Hooks:       {len(hooks)} (expected {EXPECTED_HOOKS})")
    print(f"Field types: {len(fields)}")
    print(f"Models:      {len(models)}")
    print(f"Settings:    {len(settings)}")
    print(f"Routes:      {len(routes)}")

    if len(methods) != EXPECTED_APP_METHODS:
        print("WARNING: App method count drifted; update the parser/expectation.")
    if len(hooks) != EXPECTED_HOOKS:
        print("WARNING: hook count drifted; update the parser/expectation.")

    out: Path = args.out
    write(out / "app-methods.md", render_methods(methods))
    write(out / "hooks.md", render_hooks(methods))
    write(out / "field-types.md", render_fields(fields))
    write(out / "settings-keys.md", render_settings(settings))
    write(out / "models.md", render_models(models))
    write(out / "routes.md", render_routes(routes))


if __name__ == "__main__":
    main()