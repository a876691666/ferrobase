#!/usr/bin/env python3
"""Generate the Rust dependency license bundle for Ferrobase.

The report is derived from `Cargo.lock` through `cargo metadata` and from the
license files shipped in each crate's unpacked source directory, so it has no
network or tooling dependency beyond a Rust toolchain. It is deterministic:
no timestamps, no absolute paths, and every table is sorted explicitly.

Usage:
    python3 scripts/gen_rust_licenses.py            # write docs/RUST_DEPENDENCIES.md
    python3 scripts/gen_rust_licenses.py --check    # verify the committed copy
    python3 scripts/gen_rust_licenses.py --quiet    # silence success output

`--check --strict-revision` also fails when the advisory `Source revision` row
is stale (i.e. a full byte-for-byte comparison).

Exit status:
    0  report written, or the committed report matches and the policy passes
    1  license policy failure, drift in `--check` mode, or a tooling error

Policy summary: permissive licenses only (MIT, Apache-2.0, BSD-2/3-Clause,
ISC, Zlib, 0BSD, Unicode-3.0/DFS, CC0-1.0, MIT-0, CDLA-Permissive-2.0,
BSL-1.0, Unlicense, Apache-2.0 WITH LLVM-exception). An `OR` expression is
accepted when one branch is allowed; an `AND` expression needs every branch.
GPL/AGPL/SSPL/CPAL/OSL/EPL-only expressions and crates without license
metadata fail the check.

`--check` compares byte for byte, except for the single `Source revision` row
in the provenance table. That row records `git rev-parse HEAD`, and committing
the report necessarily moves HEAD, so a self-referential row can never be
self-consistent; ignoring it lets the check gate releases instead of failing
on every tag. The `Cargo.lock` SHA-256 and all package rows are compared
strictly.
"""

from __future__ import annotations

import argparse
import difflib
import hashlib
import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_OUTPUT = ROOT / "docs" / "RUST_DEPENDENCIES.md"

# Top-level license-ish files inside an unpacked crate source directory.
TEXT_PATTERNS = ("LICENSE*", "LICENCE*", "COPYING*", "NOTICE*", "UNLICENSE*")

# Refuse to inline more than this from one file. Real license texts are far
# smaller; the cap only guards against a crate that mislabels a blob as LICENSE.
MAX_TEXT_CHARS = 32_000
MAX_FILE_BYTES = 512 * 1024
SOFT_SIZE_WARN_BYTES = 1_900_000

ALLOWED_LICENSES = {
    "0BSD",
    "Apache-2.0",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "BSL-1.0",
    "CC0-1.0",
    "CDLA-Permissive-2.0",
    "ISC",
    "MIT",
    "MIT-0",
    "Unicode-3.0",
    "Unicode-DFS-2016",  # pre-3.0 SPDX name for the same Unicode license
    "Unlicense",
    "Zlib",
}

ALLOWED_WITH_EXCEPTIONS = {("Apache-2.0", "LLVM-exception")}

# Copyleft families called out explicitly by the policy.
DENIED_FAMILY_RE = re.compile(r"^(?:A?GPL|LGPL|SSPL|CPAL|OSL|EPL)-")

TOKEN_RE = re.compile(r"\s*(?:(AND|OR|WITH)\b|(/)|(\()|(\))|([A-Za-z0-9][A-Za-z0-9.+\-]*))")

REVISION_ROW_RE = re.compile(r"^\| Source revision\b.*$", re.MULTILINE)


class ExpressionError(ValueError):
    """Raised when an SPDX-like license expression cannot be parsed."""


def version_key(version: str) -> tuple:
    """Sort key that orders `0.9.1` before `0.10.0` instead of after it."""
    parts = []
    for chunk in re.split(r"[.+-]", version):
        if chunk.isdigit():
            parts.append((0, int(chunk), ""))
        else:
            parts.append((1, 0, chunk))
    return tuple(parts)


# ---------------------------------------------------------------------------
# License expression parsing and policy evaluation
# ---------------------------------------------------------------------------


def tokenize(expression: str) -> list:
    tokens = []
    pos = 0
    text = expression.strip()
    while pos < len(text):
        match = TOKEN_RE.match(text, pos)
        if not match:
            raise ExpressionError(f"unexpected input at {text[pos:]!r}")
        operator, slash, open_paren, close_paren, ident = match.groups()
        if operator:
            tokens.append(operator)
        elif slash:
            tokens.append("/")
        elif open_paren:
            tokens.append("(")
        elif close_paren:
            tokens.append(")")
        elif ident:
            tokens.append(ident)
        else:  # pragma: no cover - TOKEN_RE always matches one group
            raise ExpressionError(f"cannot tokenize {text[pos:]!r}")
        pos = match.end()
    if not tokens:
        raise ExpressionError("empty license expression")
    return tokens


class _Parser:
    """Recursive descent parser for `AND`/`OR`/`WITH` expressions.

    The legacy crates.io slash form (`MIT/Apache-2.0`) is treated as `OR`,
    which is what dual-licensing with that spelling has always meant.
    """

    def __init__(self, tokens: list) -> None:
        self.tokens = tokens
        self.pos = 0

    def peek(self):
        if self.pos >= len(self.tokens):
            return None
        return self.tokens[self.pos]

    def take(self):
        token = self.peek()
        if token is not None:
            self.pos += 1
        return token

    def parse(self):
        node = self.expression()
        if self.peek() is not None:
            raise ExpressionError(f"unexpected token {self.peek()!r}")
        return node

    def expression(self):
        branches = [self.conjunction()]
        while self.peek() in ("OR", "/"):
            self.take()
            branches.append(self.conjunction())
        return branches[0] if len(branches) == 1 else ("or", branches)

    def conjunction(self):
        branches = [self.term()]
        while self.peek() == "AND":
            self.take()
            branches.append(self.term())
        return branches[0] if len(branches) == 1 else ("and", branches)

    def term(self):
        token = self.take()
        if token is None:
            raise ExpressionError("unexpected end of expression")
        if token == "(":
            node = self.expression()
            if self.take() != ")":
                raise ExpressionError("missing closing parenthesis")
            return node
        if token in (")", "AND", "OR", "WITH", "/"):
            raise ExpressionError(f"unexpected token {token!r}")
        if self.peek() == "WITH":
            self.take()
            exception = self.take()
            if exception is None or exception in (")", "AND", "OR", "WITH", "/", "("):
                raise ExpressionError(f"missing exception after WITH in {token!r}")
            return ("lic", token, exception)
        return ("lic", token, None)


def parse_expression(expression: str):
    return _Parser(tokenize(expression)).parse()


def expression_atoms(node) -> list:
    """Every base license/exception pair mentioned anywhere in the tree."""
    if node[0] == "lic":
        return [node[1] if node[2] is None else f"{node[1]} WITH {node[2]}"]
    atoms = []
    for child in node[1]:
        atoms.extend(expression_atoms(child))
    return atoms


def atom_allowed(atom: str) -> bool:
    """True when one license/exception atom is on the allowlist."""
    if " WITH " in atom:
        name, exception = atom.split(" WITH ", 1)
        return (name, exception) in ALLOWED_WITH_EXCEPTIONS
    return atom in ALLOWED_LICENSES


def _choose(node):
    """Return the licenses selected by the policy, or None if unsatisfiable."""
    if node[0] == "lic":
        name, exception = node[1], node[2]
        if exception is not None:
            if (name, exception) in ALLOWED_WITH_EXCEPTIONS:
                return [f"{name} WITH {exception}"]
            return None
        return [name] if name in ALLOWED_LICENSES else None

    if node[0] == "and":
        chosen = []
        for child in node[1]:
            branch = _choose(child)
            if branch is None:
                return None
            chosen.extend(branch)
        return chosen

    for child in node[1]:
        branch = _choose(child)
        if branch is not None:
            return branch
    return None


def evaluate_expression(expression: str) -> dict:
    """Evaluate one declared expression against the policy."""
    try:
        node = parse_expression(expression)
    except ExpressionError as error:
        return {
            "allowed": False,
            "chosen": [],
            "atoms": [],
            "reason": f"unparseable license expression: {error}",
        }

    atoms = expression_atoms(node)
    chosen = _choose(node)
    if chosen is None:
        if any(DENIED_FAMILY_RE.match(atom.split(" ")[0]) for atom in atoms):
            reason = (
                "copyleft-only expression outside the allowlist "
                "(GPL/AGPL/SSPL/CPAL/OSL/EPL)"
            )
        else:
            reason = "license outside the allowlist"
        return {"allowed": False, "chosen": [], "atoms": atoms, "reason": reason}

    return {"allowed": True, "chosen": chosen, "atoms": atoms, "reason": None}


# ---------------------------------------------------------------------------
# cargo metadata, packages and license texts
# ---------------------------------------------------------------------------


def git_revision(root: Path) -> str:
    try:
        proc = subprocess.run(
            ["git", "rev-parse", "HEAD"],
            cwd=str(root),
            capture_output=True,
            text=True,
        )
    except OSError:
        return "unknown (no git metadata)"
    revision = proc.stdout.strip()
    if proc.returncode != 0 or not revision:
        return "unknown (no git metadata)"
    return revision


def load_metadata(root: Path) -> dict:
    proc = subprocess.run(
        ["cargo", "metadata", "--locked", "--format-version", "1"],
        cwd=str(root),
        capture_output=True,
        text=True,
    )
    if proc.returncode != 0:
        raise SystemExit(
            "error: `cargo metadata --locked --format-version 1` failed\n"
            + (proc.stderr.strip() or "(no stderr)")
        )
    try:
        return json.loads(proc.stdout)
    except json.JSONDecodeError as error:  # pragma: no cover - cargo is trusted
        raise SystemExit(f"error: cannot parse cargo metadata: {error}")


def collect_packages(metadata: dict) -> list:
    """Registry/git crates only; local workspace/path crates are Ferrobase's own."""
    workspace = set(metadata["workspace_members"])
    records = []
    for package in metadata["packages"]:
        source = package.get("source") or ""
        if package["id"] in workspace:
            continue
        if not (source.startswith("registry+") or source.startswith("git+")):
            # A path dependency that is not a workspace member: it is local code
            # covered by LICENSE, not a third-party dependency.
            continue

        declared = package.get("license")
        license_file = package.get("license_file")
        records.append(
            {
                "name": package["name"],
                "version": package["version"],
                "license": declared,
                "license_file": license_file,
                "repository": package.get("repository"),
                "crate_dir": str(Path(package["manifest_path"]).parent),
            }
        )

    for record in records:
        expression = record["license"]
        if not expression:
            record.update(
                {
                    "allowed": False,
                    "chosen": [],
                    "atoms": [],
                    "reason": "no license or license_file metadata in Cargo.toml",
                }
            )
            continue
        record.update(evaluate_expression(expression))

    records.sort(key=lambda item: (item["name"], version_key(item["version"])))
    return records


def normalize_license_text(raw: bytes) -> str:
    text = raw.decode("utf-8", "replace")
    text = text.replace("\r\n", "\n").replace("\r", "\n")
    normalized_lines = []
    for line in text.split("\n"):
        line = line.rstrip()
        if not line and normalized_lines and not normalized_lines[-1]:
            continue
        normalized_lines.append(line)
    return "\n".join(normalized_lines).strip("\n") + "\n"


def collect_license_texts(records: list):
    """Map normalized-text SHA-256 -> text plus the crates that ship it."""
    texts = {}
    without_text = []

    for record in records:
        crate_dir = Path(record["crate_dir"])
        candidates = []
        license_file = record["license_file"]
        if license_file:
            declared = crate_dir / license_file
            if declared.is_file():
                candidates.append(declared)
        for pattern in TEXT_PATTERNS:
            for path in sorted(crate_dir.glob(pattern)):
                if path.is_file():
                    candidates.append(path)

        seen = set()
        found = False
        for path in candidates:
            key = str(path)
            if key in seen:
                continue
            seen.add(key)
            try:
                raw = path.read_bytes()[:MAX_FILE_BYTES]
            except OSError:
                continue
            if not raw.strip():
                continue
            text = normalize_license_text(raw)
            if not text.strip():
                continue
            digest = hashlib.sha256(text.encode("utf-8")).hexdigest()
            slot = texts.setdefault(digest, {"text": text, "uses": []})
            slot["uses"].append((record["name"], record["version"], path.name))
            found = True

        if not found:
            without_text.append(record)

    for slot in texts.values():
        slot["uses"] = sorted(
            set(slot["uses"]),
            key=lambda use: (use[0], version_key(use[1]), use[2]),
        )
    return texts, without_text


# ---------------------------------------------------------------------------
# Rendering
# ---------------------------------------------------------------------------


def md_cell(value: str) -> str:
    """Escape a value for a Markdown table cell."""
    return value.replace("\\", "\\\\").replace("|", "\\|")


def code_span(value: str) -> str:
    if "`" not in value:
        return f"`{value}`"
    return f"`` {value} ``"


def fenced_block(text: str) -> list:
    longest_run = max((len(run) for run in re.findall(r"`+", text)), default=0)
    fence = "`" * max(3, longest_run + 1)
    if not text.endswith("\n"):
        text += "\n"
    return [fence, text.rstrip("\n"), fence]


def package_label(record) -> str:
    return f"{record['name']} {record['version']}"


def plural(count: int, singular: str, suffix: str = "s") -> str:
    return f"{count} {singular}" if count == 1 else f"{count} {singular}{suffix}"


def render_report(metadata: dict, root: Path, packages=None):
    """Build the report text plus a small stats dict for CLI output."""
    if packages is None:
        packages = collect_packages(metadata)
    texts, without_text = collect_license_texts(packages)
    revision = git_revision(root)
    lock_hash = hashlib.sha256((root / "Cargo.lock").read_bytes()).hexdigest()

    blocked = [record for record in packages if not record["allowed"]]
    allowed_count = len(packages) - len(blocked)
    verdict = "PASS" if not blocked else "FAIL"
    expressed = [record for record in packages if record["license"]]

    lines = [
        "# Rust dependency licenses",
        "",
        "<!-- Generated by scripts/gen_rust_licenses.py from Cargo.lock. Do not edit. -->",
        "",
        "This bundle covers every Rust crate that Ferrobase's workspace resolves",
        "through `Cargo.lock`: the crates linked into the shipped `ferrobase`",
        "binary as well as the build-, dev- and platform-specific crates that the",
        "workspace pins. Ferrobase's own `ferrobase-*` workspace crates are MIT",
        "code covered by [`LICENSE`](../LICENSE) and are excluded.",
        "",
        "The report is generated, never hand-edited. The",
        "`python3 scripts/gen_rust_licenses.py --check` mode rebuilds it in memory",
        "and exits non-zero on drift or on a dependency outside the policy below,",
        "so it can gate CI and packaging.",
        "",
        "## Provenance",
        "",
        "| Field | Value |",
        "|---|---|",
        f"| Source revision (`git rev-parse HEAD`) | `{revision}` |",
        f"| `Cargo.lock` SHA-256 | `{lock_hash}` |",
        f"| Generation command | `python3 scripts/gen_rust_licenses.py` |",
        f"| Drift / policy check | `python3 scripts/gen_rust_licenses.py --check` |",
        f"| Registry and git packages | {len(packages)} |",
        f"| Unique license texts | {len(texts)} |",
        f"| License policy | **{verdict}** |",
        "",
        "`Source revision` is the commit that produced this file. Committing the",
        "file moves `HEAD`, so `--check` treats that one row as advisory; every",
        "other byte, including the `Cargo.lock` hash and all package rows, is",
        "compared strictly.",
        "",
        "## Where this bundle ships",
        "",
        "| Artifact | Location |",
        "|---|---|",
        "| Source tree | `docs/RUST_DEPENDENCIES.md` |",
        "| Release archives | `docs/RUST_DEPENDENCIES.md` inside the tarball |",
        "| Container image | `/usr/share/licenses/ferrobase/RUST_DEPENDENCIES.md` |",
        "",
        "## License summary",
        "",
        "Declared SPDX expressions exactly as written in each crate's `Cargo.toml`.",
        "",
        "| SPDX expression | Packages |",
        "|---|---:|",
    ]

    counts = {}
    for record in packages:
        key = record["license"] or "(no license metadata)"
        counts[key] = counts.get(key, 0) + 1
    for expression, count in sorted(counts.items(), key=lambda item: (-item[1], item[0])):
        lines.append(f"| {md_cell(code_span(expression))} | {count} |")
    lines += [
        f"| **Total** | **{len(packages)}** |",
        "",
        "## License policy",
        "",
        "Ferrobase is MIT-licensed and distributed as source, release archives and",
        "a container image. A dependency is accepted when its declared expression",
        "can be satisfied using only these licenses:",
        "",
        "`0BSD`, `Apache-2.0` (including the `LLVM-exception`), `BSD-2-Clause`,",
        "`BSD-3-Clause`, `BSL-1.0`, `CC0-1.0`, `CDLA-Permissive-2.0`, `ISC`,",
        "`MIT`, `MIT-0`, `Unicode-3.0` (the current SPDX identifier for the",
        "Unicode/DFS license), `Unlicense`, `Zlib`.",
        "",
        "Evaluation rules:",
        "",
        "- `A OR B`: one branch is enough, so the expression is accepted when any",
        "  branch is on the allowlist; the report records which branch is used.",
        "- `A AND B`: every branch must be on the allowlist.",
        "- `A WITH E`: accepted only for `Apache-2.0 WITH LLVM-exception`.",
        "- The legacy crates.io slash spelling (`MIT/Apache-2.0`,",
        "  `Unlicense/MIT`) means `OR`; the tables keep the declared spelling and",
        "  flag the interpretation in the `Notes` column.",
        "- Expressions whose only branches are GPL, AGPL, SSPL, CPAL, OSL or EPL",
        "  fail the check, as does any crate with no `license`/`license_file`",
        "  metadata or an expression that cannot be parsed.",
        "",
        f"**Verdict: {verdict}** — {allowed_count} of {len(packages)} packages allowed,",
        f"{len(blocked)} blocked.",
        "",
    ]

    # OR choices that select an allowed branch and drop one that is not.
    rationale = {}
    for record in expressed:
        if not record["allowed"]:
            continue
        unused = [atom for atom in record["atoms"] if atom not in record["chosen"]]
        if any(not atom_allowed(atom) for atom in unused):
            rationale.setdefault(record["license"], []).append(record)

    if rationale:
        lines += [
            "### OR choices on record",
            "",
            "These expressions include a branch that is outside the allowlist",
            "(copyleft or otherwise). The policy is satisfied by the branch named",
            "below; Ferrobase does not rely on, and does not need to comply with,",
            "the unused branch.",
            "",
        ]
        for expression in sorted(rationale):
            users = rationale[expression]
            used_by = ", ".join(code_span(package_label(item)) for item in users)
            chosen = " + ".join(f"`{atom}`" for atom in users[0]["chosen"])
            unused = [
                atom for atom in users[0]["atoms"] if atom not in users[0]["chosen"]
            ]
            unused_text = ", ".join(f"`{atom}`" for atom in unused)
            lines.append(
                f"- `{expression}` — satisfied by {chosen}; unused branch(es): "
                f"{unused_text}. Used by: {used_by}."
            )
        lines.append("")

    if blocked:
        lines += [
            "### Blocked packages",
            "",
            "| Crate | Version | Declared license | Reason |",
            "|---|---|---|---|",
        ]
        for record in blocked:
            lines.append(
                "| {crate} | {version} | {license} | {reason} |".format(
                    crate=md_cell(record["name"]),
                    version=md_cell(record["version"]),
                    license=md_cell(code_span(record["license"] or "—")),
                    reason=md_cell(record["reason"] or "not allowed"),
                )
            )
        lines.append("")

    lines += [
        "## Packages",
        "",
        "One row per crate, sorted by crate name and then version. `Repository` is",
        "the URL declared in the crate manifest (`—` when none is declared). The",
        "`Notes` column flags legacy slash expressions, `license_file` metadata,",
        "missing license metadata and OR choices that drop a non-permissive branch.",
        "",
        "| Crate | Version | License (declared) | Repository | Notes |",
        "|---|---|---|---|---|",
    ]

    for record in packages:
        notes = []
        if not record["license"]:
            notes.append("no `license` field in Cargo.toml")
        if record["license_file"]:
            notes.append(f"`license_file` = `{record['license_file']}`")
        if record["license"] and "/" in record["license"] and " OR " not in record["license"]:
            notes.append("legacy `A/B` form read as `A OR B`")
        if record["allowed"]:
            unused = [atom for atom in record["atoms"] if atom not in record["chosen"]]
            if any(not atom_allowed(atom) for atom in unused):
                notes.append(
                    "policy satisfied via "
                    + " + ".join(f"`{atom}`" for atom in record["chosen"])
                    + "; "
                    + ", ".join(f"`{atom}`" for atom in unused if not atom_allowed(atom))
                    + " unused"
                )
        lines.append(
            "| {crate} | {version} | {license} | {repo} | {notes} |".format(
                crate=md_cell(code_span(record["name"])),
                version=md_cell(record["version"]),
                license=md_cell(
                    code_span(record["license"]) if record["license"] else "—"
                ),
                repo=md_cell(record["repository"] or "—"),
                notes=md_cell("; ".join(notes) if notes else "—"),
            )
        )
    lines.append("")

    # Appendix: deduplicated license texts.
    ordered = sorted(texts.items(), key=lambda item: (-len(item[1]["uses"]), item[0]))
    covered = len(packages) - len(without_text)
    lines += [
        "## License texts (appendix)",
        "",
        "Each crate's unpacked source directory, as reported by `cargo metadata`,",
        "was searched for top-level `LICENSE*`, `LICENCE*`, `COPYING*`, `NOTICE*`",
        "and `UNLICENSE*` files plus any `license_file` declared in `Cargo.toml`.",
        "Texts are normalized (CRLF to LF, trailing spaces and repeated blank",
        "lines removed) and deduplicated by the SHA-256 of the normalized text,",
        "so a license shared by many crates appears once. Apart from that",
        "whitespace normalization the texts are reproduced verbatim.",
        "",
        f"{covered} of {len(packages)} packages ship at least one license text",
        f"file; {len(texts)} unique texts cover them. The remaining",
        f"{len(without_text)} packages are listed at the end with their declared",
        "SPDX license.",
        "",
    ]

    for index, (digest, slot) in enumerate(ordered, 1):
        uses = slot["uses"]
        names = ", ".join(
            code_span(f"{name} {version} ({filename})")
            for name, version, filename in uses
        )
        lines += [
            f"### Text {index} — {plural(len(uses), 'package')} — `sha256:{digest[:16]}`",
            "",
            f"Used by: {names}",
            "",
        ]
        body = slot["text"]
        truncated = False
        if len(body) > MAX_TEXT_CHARS:
            head = body[:MAX_TEXT_CHARS]
            if "\n" in head:
                head = head.rsplit("\n", 1)[0]
            body = head + "\n"
            truncated = True
        lines += fenced_block(body.rstrip("\n"))
        if truncated:
            lines += [
                "",
                f"_[Truncated at {MAX_TEXT_CHARS} characters; the full text is in",
                "the crate's source archive.]_",
            ]
        lines.append("")

    lines += [
        "## Packages without a bundled license text",
        "",
        "These crates publish no license file in their archive. The declared SPDX",
        "expression from their `Cargo.toml` is authoritative; the upstream",
        "repository (column) carries the notice.",
        "",
        "| Crate | Version | Declared license | Repository |",
        "|---|---|---|---|",
    ]
    for record in sorted(
        without_text, key=lambda item: (item["name"], version_key(item["version"]))
    ):
        lines.append(
            "| {crate} | {version} | {license} | {repo} |".format(
                crate=md_cell(code_span(record["name"])),
                version=md_cell(record["version"]),
                license=md_cell(
                    code_span(record["license"]) if record["license"] else "—"
                ),
                repo=md_cell(record["repository"] or "—"),
            )
        )
    lines.append("")

    stats = {
        "packages": len(packages),
        "allowed": allowed_count,
        "blocked": blocked,
        "texts": len(texts),
        "without_text": len(without_text),
    }
    return "\n".join(lines), stats


def report_blocked(blocked: list) -> None:
    print("error: license policy failed for:", file=sys.stderr)
    for record in blocked:
        print(
            f"  {record['name']} {record['version']}: "
            f"{record['license'] or '(no license metadata)'} — {record['reason']}",
            file=sys.stderr,
        )


def strip_revision_row(text: str) -> str:
    return REVISION_ROW_RE.sub("| Source revision (`git rev-parse HEAD`) | `<ignored>` |", text)


# ---------------------------------------------------------------------------
# Entry point
# ---------------------------------------------------------------------------


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(
        description="Generate or verify Ferrobase's Rust dependency license bundle."
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="regenerate in memory and fail if the committed file has drifted",
    )
    parser.add_argument(
        "--quiet",
        action="store_true",
        help="suppress success/failure chatter (errors still go to stderr)",
    )
    parser.add_argument(
        "--strict-revision",
        action="store_true",
        help=(
            "with --check, also fail when the advisory Source revision row is "
            "stale (full byte-for-byte comparison)"
        ),
    )
    parser.add_argument(
        "--output",
        default=str(DEFAULT_OUTPUT),
        help="report path (default: docs/RUST_DEPENDENCIES.md)",
    )
    args = parser.parse_args(argv)

    output = Path(args.output)
    if not output.is_absolute():
        output = ROOT / output

    metadata = load_metadata(ROOT)
    packages = collect_packages(metadata)
    report, stats = render_report(metadata, ROOT, packages)
    blocked = stats["blocked"]

    if args.check:
        # The gate must fail on a disallowed dependency even if a previous run
        # committed the (already failing) report verbatim.
        if blocked:
            report_blocked(blocked)
            return 1

        if not output.is_file():
            print(f"error: {output} does not exist; run the generator", file=sys.stderr)
            return 1

        committed_bytes = output.read_bytes()
        if committed_bytes == report.encode("utf-8"):
            if not args.quiet:
                print(f"{output} is up to date; license policy PASS")
                print(
                    f"  {stats['packages']} third-party packages checked, "
                    f"{stats['texts']} unique license texts"
                )
            return 0

        committed = committed_bytes.decode("utf-8", "replace")
        if not args.strict_revision and (
            strip_revision_row(committed) == strip_revision_row(report)
        ):
            if not args.quiet:
                print(
                    f"{output} content is up to date (only the advisory Source "
                    "revision row differs); license policy PASS",
                    file=sys.stderr,
                )
            return 0

        print(
            f"error: {output} is out of date; run "
            "`python3 scripts/gen_rust_licenses.py`",
            file=sys.stderr,
        )
        diff = list(
            difflib.unified_diff(
                committed.splitlines(),
                report.splitlines(),
                fromfile=str(output),
                tofile="regenerated",
                lineterm="",
                n=2,
            )
        )
        for line in diff[:80]:
            print(line, file=sys.stderr)
        if len(diff) > 80:
            print(f"... {len(diff) - 80} more diff lines", file=sys.stderr)
        return 1

    output.parent.mkdir(parents=True, exist_ok=True)
    # Write bytes so the file is byte-identical on every platform (no CRLF
    # translation from text mode), which is what `--check` compares.
    output.write_bytes(report.encode("utf-8"))
    size = output.stat().st_size

    if not args.quiet:
        print(f"wrote {output} ({size} bytes)")
        print(f"  third-party packages: {stats['packages']}")
        print(f"  unique license texts: {stats['texts']}")
        print(f"  license policy: {'PASS' if not blocked else 'FAIL'}")

    if size > SOFT_SIZE_WARN_BYTES:
        print(
            f"warning: {output} is {size} bytes; the bundle is meant to stay "
            "under roughly 2 MB",
            file=sys.stderr,
        )

    if blocked:
        report_blocked(blocked)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())