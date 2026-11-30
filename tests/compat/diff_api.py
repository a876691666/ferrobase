#!/usr/bin/env python3
"""Differential API contract runner for Ferrobase vs PocketBase.

The runner replays a list of HTTP cases against two servers (the Go
PocketBase oracle and the Rust Ferrobase binary), then compares:

* the status code (and optionally the status the oracle is expected to return),
* a selected set of response headers (security headers, CORS/Vary,
  content-type and, when both sides sent a body, content-length),
* the response body (parsed JSON by default, raw text when it is not JSON).

Volatile values are normalized before the comparison so that generated ids,
timestamps and tokens do not cause false failures.  Known, deliberate gaps can
be marked ``xfail``; the runner then *verifies* that the failure is still the
expected one instead of hiding it.

Stateful cases (auth, relations, uploads) use **fixtures**: a declarative list
of setup requests executed once per server before the cases of that file.
Fixture responses can be mined for variables (``"extract": {"token": "token"}``)
which later fixtures/cases reference as ``${token}``.  Variables are resolved
per side, so the oracle and Ferrobase may receive their own ids/tokens while
the compared responses stay identical.  Two builtin variables are always
available: ``${su_email}`` and ``${su_password}`` (the superuser seeded by
``scripts/compat/oracle.sh``).

Cases and fixtures may also send a real ``multipart/form-data`` request, which
is needed to cover record file uploads (see ``_build_request_body``).

Realtime/SSE is intentionally **not** covered here: the runner is a strict
request/response differ and does not keep a streaming connection open.  It is
tracked separately by ``crates/ferrobase-realtime`` tests.

Stdlib only: this file must run with the system ``python3`` and no pip
installs.  See ``tests/compat/README.md`` for the case-file schema.
"""

from __future__ import annotations

import argparse
import dataclasses
import datetime
import difflib
import json
import re
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

SCRIPT_DIR = Path(__file__).resolve().parent
DEFAULT_CASES_DIR = SCRIPT_DIR / "cases"
DEFAULT_GOLDEN_DIR = SCRIPT_DIR / "golden"

VOLATILE_SENTINEL = "<volatile>"

#: JSON keys whose values are replaced by ``<volatile>`` on both sides.
DEFAULT_NORMALIZE_KEYS: Tuple[str, ...] = (
    "id",
    "created",
    "updated",
    "token",
    "adminToken",
    "refreshToken",
    "accessToken",
)

#: Named normalizers applied to string values, in order.
DEFAULT_NORMALIZERS: Tuple[str, ...] = (
    "mask_ids",
    "mask_timestamps",
    "mask_jwt",
)

#: Headers compared for every case unless the case overrides them.
DEFAULT_COMPARE_HEADERS: Tuple[str, ...] = (
    "content-type",
    "x-xss-protection",
    "x-content-type-options",
    "x-frame-options",
    "cross-origin-opener-policy",
    "vary",
    "access-control-allow-origin",
    "access-control-allow-methods",
    "access-control-allow-headers",
    "access-control-expose-headers",
    "access-control-max-age",
    "allow",
)

#: Response headers that are always treated as volatile.
VOLATILE_HEADERS = ("date",)

#: Transport-level headers that are not part of the application contract and
#: are therefore not stored in golden files.
TRANSPORT_HEADERS = ("connection", "keep-alive", "proxy-connection", "transfer-encoding")

_JSON_BODY_MODES = ("auto", "json", "text", "none")

#: Deterministic multipart boundary: requests are not compared byte-for-byte,
#: but a fixed boundary keeps failures reproducible.
_MULTIPART_BOUNDARY = "----ferrobase-compat-boundary"

_PLACEHOLDER_RE = re.compile(r"\$\{([A-Za-z0-9_][A-Za-z0-9_.-]*)\}")

_MISSING = object()

#: ``filename="..."`` parameter inside a ``Content-Disposition`` header.
_DISPOSITION_FILENAME_RE = re.compile(r'filename="[^"]*"')

_ID_RE = re.compile(r"^[a-z0-9]{15}$")
_TIMESTAMP_RE = re.compile(
    r"^\d{4}-\d{2}-\d{2}[ T]\d{2}:\d{2}:\d{2}(?:\.\d{1,6})?Z$"
)
_JWT_RE = re.compile(r"^[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]+$")


class CaseError(ValueError):
    """Raised when a case file or the CLI arguments are invalid."""


class VariableError(ValueError):
    """Raised when a ``${name}`` placeholder cannot be resolved."""


@dataclasses.dataclass
class MultipartFile:
    """One file part of a ``multipart/form-data`` request body."""

    field: str
    filename: str
    content: str
    content_type: str = "application/octet-stream"


@dataclasses.dataclass
class Multipart:
    """A declarative ``multipart/form-data`` body."""

    fields: Dict[str, str]
    files: List[MultipartFile]
    boundary: str = _MULTIPART_BOUNDARY


@dataclasses.dataclass
class Fixture:
    """A setup request executed once per server before a file's cases."""

    name: str
    method: str
    path: str
    headers: Dict[str, str]
    body: Any
    multipart: Optional[Multipart]
    expect_status: Tuple[int, ...]
    extract: Dict[str, str]
    group: int
    #: Milliseconds to sleep before (or instead of) this fixture request. Used
    #: to wait for PocketBase's 3s batched log writer before reading `/api/logs`.
    pause_ms: int = 0


class _NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Surfaces 3xx responses instead of following them, so parity covers them."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):  # noqa: ANN001
        return None


# Localhost should never go through an HTTP proxy, and redirects are part of
# the observed contract (returning None makes urllib raise HTTPError with the
# original 3xx status).
_OPENER = urllib.request.build_opener(
    urllib.request.ProxyHandler({}),
    _NoRedirectHandler(),
)


@dataclasses.dataclass
class Response:
    """A normalized HTTP response."""

    status: int
    headers: Dict[str, List[str]]
    body: bytes
    error: Optional[str] = None

    def header(self, name: str) -> Optional[List[str]]:
        return self.headers.get(name.lower())


@dataclasses.dataclass
class Case:
    """A single request/response contract case."""

    name: str
    method: str
    path: str
    headers: Dict[str, str]
    body: Any
    multipart: Optional[Multipart]
    expected_status: Optional[int]
    compare_headers: Tuple[str, ...]
    compare_body: str
    normalize_keys: Tuple[str, ...]
    normalizers: Tuple[str, ...]
    #: Compare the automatic Content-Length header. Disable when the body is
    #: legitimately normalized (masked paths) or the oracle streams chunked.
    compare_content_length: bool
    xfail: Optional[Dict[str, Any]]
    golden: Optional[str]
    description: str
    source: str
    fixtures: Tuple[Fixture, ...]
    fixture_group: int
    extract: Dict[str, str]


@dataclasses.dataclass
class Difference:
    """One concrete disagreement between oracle and Ferrobase."""

    kind: str
    message: str


@dataclasses.dataclass
class CaseResult:
    """Outcome of one case."""

    case: Case
    reference: Response
    candidate: Response
    diffs: List[Difference]
    outcome: str
    note: str = ""
    body_diff: Optional[str] = None


# ---------------------------------------------------------------------------
# Case loading
# ---------------------------------------------------------------------------


def _load_json(path: Path) -> Any:
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except OSError as err:
        raise CaseError("cannot read case file {}: {}".format(path, err)) from err
    except json.JSONDecodeError as err:
        raise CaseError(
            "invalid JSON in case file {}: line {} column {}: {}".format(
                path, err.lineno, err.colno, err.msg
            )
        ) from err


def _as_str_tuple(value: Any, field: str, source: str) -> Tuple[str, ...]:
    if value is None:
        raise CaseError("{}: '{}' must be a list of strings".format(source, field))
    if not isinstance(value, (list, tuple)):
        raise CaseError("{}: '{}' must be a list of strings".format(source, field))
    out = []
    for item in value:
        if not isinstance(item, str) or not item:
            raise CaseError(
                "{}: '{}' must contain non-empty strings".format(source, field)
            )
        out.append(item)
    return tuple(out)


def _parse_extract(raw: Any, source: str) -> Dict[str, str]:
    if raw is None:
        return {}
    if not isinstance(raw, dict):
        raise CaseError("{}: 'extract' must be an object".format(source))
    out: Dict[str, str] = {}
    for name, path in raw.items():
        if not isinstance(name, str) or not name:
            raise CaseError(
                "{}: 'extract' names must be non-empty strings".format(source)
            )
        if not isinstance(path, str) or not path:
            raise CaseError(
                "{}: 'extract.{}' must be a JSON path string".format(source, name)
            )
        out[name] = path
    return out


def _parse_multipart(raw: Any, source: str) -> Optional[Multipart]:
    if raw is None:
        return None
    if not isinstance(raw, dict):
        raise CaseError("{}: 'multipart' must be an object".format(source))
    fields_raw = raw.get("fields") or {}
    if not isinstance(fields_raw, dict):
        raise CaseError("{}: 'multipart.fields' must be an object".format(source))
    fields: Dict[str, str] = {}
    for name, value in fields_raw.items():
        if not isinstance(name, str) or not isinstance(value, str):
            raise CaseError(
                "{}: 'multipart.fields' must map strings to strings".format(source)
            )
        fields[name] = value
    files_raw = raw.get("files") or []
    if not isinstance(files_raw, list):
        raise CaseError("{}: 'multipart.files' must be a list".format(source))
    files: List[MultipartFile] = []
    for index, entry in enumerate(files_raw):
        where = "{}.files[{}]".format(source, index)
        if not isinstance(entry, dict):
            raise CaseError("{}: file part must be an object".format(where))
        field = entry.get("field")
        filename = entry.get("filename")
        content = entry.get("content")
        content_type = entry.get("content_type", "application/octet-stream")
        if not isinstance(field, str) or not field:
            raise CaseError("{}: 'field' is required".format(where))
        if not isinstance(filename, str) or not filename:
            raise CaseError("{}: 'filename' is required".format(where))
        if not isinstance(content, str):
            raise CaseError("{}: 'content' must be a string".format(where))
        if not isinstance(content_type, str) or not content_type:
            raise CaseError("{}: 'content_type' must be a string".format(where))
        files.append(MultipartFile(field, filename, content, content_type))
    if not fields and not files:
        raise CaseError("{}: 'multipart' needs fields and/or files".format(source))
    return Multipart(fields=fields, files=files)


def _encode_multipart(
    multipart: Multipart, variables: Dict[str, str], where: str
) -> bytes:
    boundary = multipart.boundary
    chunks: List[bytes] = []
    for name, value in multipart.fields.items():
        value = _substitute(value, variables, where)
        chunks.append(
            (
                "--{boundary}\r\n"
                'Content-Disposition: form-data; name="{name}"\r\n\r\n'
                "{value}\r\n"
            )
            .format(boundary=boundary, name=name, value=value)
            .encode("utf-8")
        )
    for part in multipart.files:
        filename = _substitute(part.filename, variables, where)
        content = _substitute(part.content, variables, where)
        chunks.append(
            (
                "--{boundary}\r\n"
                "Content-Disposition: form-data; "
                'name="{field}"; filename="{filename}"\r\n'
                "Content-Type: {content_type}\r\n\r\n"
                "{content}\r\n"
            )
            .format(
                boundary=boundary,
                field=part.field,
                filename=filename,
                content_type=part.content_type,
                content=content,
            )
            .encode("utf-8")
        )
    chunks.append("--{}--\r\n".format(boundary).encode("utf-8"))
    return b"".join(chunks)


def _substitute(value: Any, variables: Dict[str, str], where: str) -> Any:
    """Replaces ``${name}`` placeholders in strings, recursively."""
    if isinstance(value, str):

        def replace(match: "re.Match[str]") -> str:
            name = match.group(1)
            if name not in variables:
                raise VariableError(
                    "undefined variable ${{{}}} in {}".format(name, where)
                )
            return variables[name]

        return _PLACEHOLDER_RE.sub(replace, value)
    if isinstance(value, dict):
        return {key: _substitute(item, variables, where) for key, item in value.items()}
    if isinstance(value, list):
        return [_substitute(item, variables, where) for item in value]
    return value


def _build_request_body(
    spec: Any, headers: Dict[str, str], variables: Dict[str, str]
) -> Optional[bytes]:
    """Builds the request body after placeholder substitution."""
    where = getattr(spec, "name", "case")
    raw = spec.body
    if spec.multipart is not None:
        if raw is not None:
            raise VariableError(
                "{}: 'body' and 'multipart' are mutually exclusive".format(where)
            )
        boundary = spec.multipart.boundary
        if not any(name.lower() == "content-type" for name in headers):
            headers["Content-Type"] = "multipart/form-data; boundary={}".format(
                boundary
            )
        return _encode_multipart(spec.multipart, variables, where)

    if raw is None:
        return None
    raw = _substitute(raw, variables, where)
    if isinstance(raw, str):
        return raw.encode("utf-8")
    if not any(name.lower() == "content-type" for name in headers):
        headers["Content-Type"] = "application/json"
    return json.dumps(raw, separators=(",", ":"), ensure_ascii=False).encode("utf-8")


def _parse_xfail(raw: Any, source: str) -> Optional[Dict[str, Any]]:
    if raw is None or raw is False:
        return None
    if raw is True:
        return {"reason": "known difference", "expected_diff_kinds": None}
    if not isinstance(raw, dict):
        raise CaseError("{}: 'xfail' must be a bool or object".format(source))
    reason = raw.get("reason")
    if not isinstance(reason, str) or not reason.strip():
        raise CaseError("{}: 'xfail.reason' is required".format(source))
    kinds = raw.get("expected_diff_kinds")
    if kinds is not None:
        if not isinstance(kinds, list) or not all(
            isinstance(item, str) and item for item in kinds
        ):
            raise CaseError(
                "{}: 'xfail.expected_diff_kinds' must be a list of strings".format(
                    source
                )
            )
        kinds = list(kinds)
    return {"reason": reason.strip(), "expected_diff_kinds": kinds}


def _request_parts(
    merged: Dict[str, Any], where: str
) -> Tuple[str, str, Dict[str, str], Any, Optional[Multipart]]:
    """Validates the request fields shared by cases and fixtures."""
    method = merged.get("method")
    if not isinstance(method, str) or not method.strip():
        raise CaseError("{}: 'method' is required".format(where))
    method = method.strip().upper()

    path = merged.get("path")
    if not isinstance(path, str) or not path.startswith("/"):
        raise CaseError("{}: 'path' must start with '/'".format(where))

    headers_raw = merged.get("headers") or {}
    if not isinstance(headers_raw, dict):
        raise CaseError("{}: 'headers' must be an object".format(where))
    headers: Dict[str, str] = {}
    for key, value in headers_raw.items():
        if not isinstance(key, str) or not isinstance(value, str):
            raise CaseError("{}: headers must map strings to strings".format(where))
        headers[key] = value

    body = merged.get("body")
    if body is not None and not isinstance(body, (str, dict, list)):
        raise CaseError(
            "{}: 'body' must be a string, object or array".format(where)
        )
    multipart = _parse_multipart(merged.get("multipart"), where)
    if body is not None and multipart is not None:
        raise CaseError(
            "{}: 'body' and 'multipart' are mutually exclusive".format(where)
        )

    return method, path, headers, body, multipart


def _fixture_from_dict(
    entry: Dict[str, Any], source: str, index: int, group: int
) -> Fixture:
    where = "{} fixtures[{}]".format(source, index)
    if not isinstance(entry, dict):
        raise CaseError("{}: fixture must be an object".format(where))

    name = entry.get("name")
    if not isinstance(name, str) or not name.strip():
        raise CaseError("{}: 'name' is required".format(where))
    where = "{} ({})".format(where, name)

    pause_ms = entry.get("pause_ms", 0)
    if isinstance(pause_ms, bool) or not isinstance(pause_ms, int) or pause_ms < 0:
        raise CaseError("{}: 'pause_ms' must be a non-negative integer".format(where))

    if "method" not in entry and "path" not in entry:
        if pause_ms <= 0:
            raise CaseError(
                "{}: a fixture needs 'method'/'path' or a positive 'pause_ms'".format(
                    where
                )
            )
        method, path, headers, body, multipart = "", "", {}, None, None
    else:
        method, path, headers, body, multipart = _request_parts(entry, where)

    expected = entry.get("expect_status")
    if expected is None:
        expect_status = tuple(range(200, 300))
    elif isinstance(expected, bool):
        raise CaseError("{}: 'expect_status' must be an integer or list".format(where))
    elif isinstance(expected, int):
        expect_status = (expected,)
    elif isinstance(expected, list) and all(
        isinstance(item, int) and not isinstance(item, bool) for item in expected
    ):
        expect_status = tuple(expected)
    else:
        raise CaseError("{}: 'expect_status' must be an integer or list".format(where))

    return Fixture(
        name=name.strip(),
        method=method,
        path=path,
        headers=headers,
        body=body,
        multipart=multipart,
        expect_status=expect_status,
        extract=_parse_extract(entry.get("extract"), where),
        group=group,
        pause_ms=pause_ms,
    )


def _case_from_dict(
    entry: Dict[str, Any],
    source: str,
    index: int,
    defaults: Dict[str, Any],
    fixtures: Tuple[Fixture, ...],
    fixture_group: int,
) -> Case:
    where = "{}[{}]".format(source, index)
    if not isinstance(entry, dict):
        raise CaseError("{}: case must be an object".format(where))

    merged: Dict[str, Any] = dict(defaults)
    merged.update(entry)

    name = merged.get("name")
    if not isinstance(name, str) or not name.strip():
        raise CaseError("{}: 'name' is required".format(where))
    where = "{} ({})".format(where, name)

    method, path, headers, body, multipart = _request_parts(merged, where)

    expected_status = merged.get("expected_status")
    if expected_status is not None and (
        isinstance(expected_status, bool) or not isinstance(expected_status, int)
    ):
        raise CaseError("{}: 'expected_status' must be an integer".format(where))

    compare_headers = DEFAULT_COMPARE_HEADERS
    if "compare_headers" in merged:
        compare_headers = tuple(
            header.lower()
            for header in _as_str_tuple(
                merged.get("compare_headers"), "compare_headers", where
            )
        )

    compare_body = merged.get("compare_body", "auto")
    if compare_body not in _JSON_BODY_MODES:
        raise CaseError(
            "{}: 'compare_body' must be one of {}".format(
                where, ", ".join(_JSON_BODY_MODES)
            )
        )

    normalize_keys = DEFAULT_NORMALIZE_KEYS
    if "normalize_keys" in merged:
        normalize_keys = _as_str_tuple(
            merged.get("normalize_keys"), "normalize_keys", where
        )

    normalizers = DEFAULT_NORMALIZERS
    if "normalizers" in merged:
        normalizers = _as_str_tuple(merged.get("normalizers"), "normalizers", where)

    compare_content_length = merged.get("compare_content_length", True)
    if not isinstance(compare_content_length, bool):
        raise CaseError("{}: 'compare_content_length' must be a boolean".format(where))

    xfail = _parse_xfail(merged.get("xfail"), where)

    golden = merged.get("golden")
    if golden is not None and (not isinstance(golden, str) or not golden):
        raise CaseError("{}: 'golden' must be a file name".format(where))

    description = merged.get("description", "")
    if not isinstance(description, str):
        raise CaseError("{}: 'description' must be a string".format(where))

    return Case(
        name=name.strip(),
        method=method,
        path=path,
        headers=headers,
        body=body,
        multipart=multipart,
        expected_status=expected_status,
        compare_headers=compare_headers,
        compare_body=compare_body,
        normalize_keys=normalize_keys,
        normalizers=normalizers,
        compare_content_length=compare_content_length,
        xfail=xfail,
        golden=golden,
        description=description,
        source=source,
        fixtures=fixtures,
        fixture_group=fixture_group,
        extract=_parse_extract(merged.get("extract"), where),
    )


def load_cases(paths: Sequence[Path]) -> List[Case]:
    """Loads and validates all cases from ``paths`` (JSON files, in order)."""
    cases: List[Case] = []
    seen: Dict[str, str] = {}
    group_counter = 0

    for path in paths:
        data = _load_json(path)
        if isinstance(data, dict):
            defaults = data.get("defaults") or {}
            if not isinstance(defaults, dict):
                raise CaseError("{}: 'defaults' must be an object".format(path))
            raw_cases = data.get("cases")
            if raw_cases is None:
                raise CaseError("{}: missing 'cases' list".format(path))
            raw_fixtures = data.get("fixtures") or []
            if not isinstance(raw_fixtures, list):
                raise CaseError("{}: 'fixtures' must be a list".format(path))
        else:
            defaults = {}
            raw_cases = data
            raw_fixtures = []

        if not isinstance(raw_cases, list):
            raise CaseError("{}: 'cases' must be a list".format(path))

        if raw_fixtures:
            fixture_group = group_counter
            group_counter += 1
            fixtures = tuple(
                _fixture_from_dict(entry, str(path), index, fixture_group)
                for index, entry in enumerate(raw_fixtures)
            )
        else:
            fixture_group = -1
            fixtures = ()

        for index, entry in enumerate(raw_cases):
            case = _case_from_dict(
                entry, str(path), index, defaults, fixtures, fixture_group
            )
            if case.name in seen:
                raise CaseError(
                    "duplicate case name {!r} in {} and {}".format(
                        case.name, seen[case.name], path
                    )
                )
            seen[case.name] = str(path)
            cases.append(case)

    if not cases:
        raise CaseError("no cases found (looked at: {})".format(
            ", ".join(str(path) for path in paths) or "<none>"
        ))
    return cases


def discover_case_files(cases_dir: Path) -> List[Path]:
    if not cases_dir.is_dir():
        raise CaseError("cases directory not found: {}".format(cases_dir))
    paths = sorted(cases_dir.glob("*.json"))
    if not paths:
        raise CaseError("no *.json case files in {}".format(cases_dir))
    return paths


# ---------------------------------------------------------------------------
# HTTP
# ---------------------------------------------------------------------------


def canonical_headers(message: Any) -> Dict[str, List[str]]:
    """Lower-cases header names and preserves repeated values."""
    headers: Dict[str, List[str]] = {}
    if message is None:
        return headers
    for name, value in message.items():
        headers.setdefault(name.lower(), []).append(value)
    return headers


def perform_request(
    base_url: str, spec: Any, timeout: float, variables: Dict[str, str]
) -> Response:
    """Executes one case/fixture; transport and variable errors become ``error``."""
    where = getattr(spec, "name", "case")
    try:
        path = _substitute(spec.path, variables, where)
        headers = {
            name: _substitute(value, variables, where)
            for name, value in spec.headers.items()
        }
        body = _build_request_body(spec, headers, variables)
    except VariableError as err:
        return Response(status=0, headers={}, body=b"", error=str(err))

    url = base_url.rstrip("/") + path
    request = urllib.request.Request(url, data=body, method=spec.method)
    for name, value in headers.items():
        request.add_header(name, value)

    try:
        with _OPENER.open(request, timeout=timeout) as raw:
            payload = b"" if spec.method == "HEAD" else raw.read()
            return Response(
                status=raw.status,
                headers=canonical_headers(raw.headers),
                body=payload,
            )
    except urllib.error.HTTPError as err:
        payload = b"" if spec.method == "HEAD" else err.read()
        return Response(
            status=err.code,
            headers=canonical_headers(err.headers),
            body=payload,
        )
    except Exception as err:  # noqa: BLE001 - surfaced as a failed case
        return Response(
            status=0,
            headers={},
            body=b"",
            error="{}: {}".format(type(err).__name__, err),
        )


# ---------------------------------------------------------------------------
# Normalization
# ---------------------------------------------------------------------------


def _replace_volatile_keys(value: Any, keys: Sequence[str]) -> Any:
    if isinstance(value, dict):
        return {
            key: (
                VOLATILE_SENTINEL
                if key in keys and item is not None
                else _replace_volatile_keys(item, keys)
            )
            for key, item in value.items()
        }
    if isinstance(value, list):
        return [_replace_volatile_keys(item, keys) for item in value]
    return value


def _transform_strings(value: Any, transform: Any) -> Any:
    if isinstance(value, dict):
        return {key: _transform_strings(item, transform) for key, item in value.items()}
    if isinstance(value, list):
        return [_transform_strings(item, transform) for item in value]
    if isinstance(value, str):
        return transform(value)
    return value


def _drop_keys(value: Any, keys: Sequence[str]) -> Any:
    if isinstance(value, dict):
        return {
            key: _drop_keys(item, keys)
            for key, item in value.items()
            if key not in keys
        }
    if isinstance(value, list):
        return [_drop_keys(item, keys) for item in value]
    return value


def _mask_ids(value: str) -> str:
    return "<id>" if _ID_RE.match(value) else value


def _mask_timestamps(value: str) -> str:
    return "<timestamp>" if _TIMESTAMP_RE.match(value) else value


def _mask_jwt(value: str) -> str:
    return "<jwt>" if _JWT_RE.match(value) else value


#: PocketBase-normalized upload name: snake-cased stem + `_<10 [a-z0-9]>` + ext,
#: e.g. `hello_world_ab12cd34ef.txt`.
_FILE_NAME_RE = re.compile(r"^[a-z0-9]+(?:_[a-z0-9]+)*_[a-z0-9]{10}\.[a-z0-9]+$")

#: Absolute `<...>/backups/<key>` prefix inside Go's local blob driver errors.
_BACKUP_PATH_RE = re.compile(r"/[^\s\"]*/backups/")

#: Random suffix inserted by Go's `normalizeName` before the extension; it is
#: visible in the backup-upload validation message.
_UPLOAD_SUFFIX_RE = re.compile(r"_[a-z0-9]{10}(?=\.zip)")


def _mask_file_names(value: str) -> str:
    return "<file>" if _FILE_NAME_RE.match(value) else value


#: Same generated-name shape as ``_FILE_NAME_RE`` but anywhere inside a larger
#: string (e.g. the ``"<name>" mime type must be one of: ...`` error message).
_FILE_NAME_TOKEN_RE = re.compile(
    r"[a-z0-9]+(?:_[a-z0-9]+)*_[a-z0-9]{10}\.[a-z0-9]+"
)


def _mask_embedded_file_names(value: str) -> str:
    return _FILE_NAME_TOKEN_RE.sub("<file>", value)


def _mask_backup_paths(value: str) -> str:
    return _BACKUP_PATH_RE.sub("<data>/backups/", value)


def _mask_upload_suffix(value: str) -> str:
    return _UPLOAD_SUFFIX_RE.sub("_<random>", value)


def _apply_normalizer(value: Any, spec: str) -> Any:
    name, _, argument = spec.partition(":")
    if name == "drop_keys":
        keys = [part.strip() for part in argument.split(",") if part.strip()]
        if not keys:
            raise CaseError("normalizer {!r} needs keys, e.g. drop_keys:a,b".format(spec))
        return _drop_keys(value, keys)
    if name == "mask_ids":
        return _transform_strings(value, _mask_ids)
    if name == "mask_timestamps":
        return _transform_strings(value, _mask_timestamps)
    if name == "mask_jwt":
        return _transform_strings(value, _mask_jwt)
    if name == "mask_file_names":
        return _transform_strings(value, _mask_file_names)
    if name == "mask_embedded_file_names":
        return _transform_strings(value, _mask_embedded_file_names)
    if name == "mask_backup_paths":
        return _transform_strings(value, _mask_backup_paths)
    if name == "mask_upload_suffix":
        return _transform_strings(value, _mask_upload_suffix)
    raise CaseError("unknown normalizer {!r}".format(spec))


def normalize_body(value: Any, case: Case) -> Any:
    """Applies key and string normalizers to a parsed JSON body."""
    normalized = _replace_volatile_keys(value, case.normalize_keys)
    for spec in case.normalizers:
        normalized = _apply_normalizer(normalized, spec)
    return normalized


def normalize_header_value(name: str, values: Optional[List[str]]) -> Any:
    if not values:
        return None
    if name in VOLATILE_HEADERS:
        return ("<volatile>",)
    if name == "vary":
        parts = set()
        for value in values:
            for part in value.split(","):
                part = part.strip()
                if part:
                    parts.add(part.lower())
        return tuple(sorted(parts))
    if name == "content-disposition":
        # Uploaded file names carry a per-server random suffix; the disposition
        # type (inline/attachment) is still compared.
        return tuple(
            _DISPOSITION_FILENAME_RE.sub('filename="<volatile>"', value)
            for value in values
        )
    return tuple(values)


def format_header_value(value: Any) -> str:
    if value is None:
        return "<absent>"
    return ", ".join(value)


# ---------------------------------------------------------------------------
# Comparison
# ---------------------------------------------------------------------------


def _decode_body(body: bytes) -> Tuple[str, bool]:
    try:
        return body.decode("utf-8"), True
    except UnicodeDecodeError:
        return body.decode("utf-8", errors="backslashreplace"), False


def parse_body(response: Response, mode: str) -> Tuple[str, Any]:
    """Returns ``(kind, value)`` where kind is json/text/empty/invalid-json."""
    if not response.body:
        return "empty", None
    text, _ = _decode_body(response.body)
    stripped = text.lstrip()
    if mode == "json" or (mode == "auto" and stripped[:1] in ("{", "[")):
        try:
            return "json", json.loads(text)
        except json.JSONDecodeError:
            return "invalid-json", text
    return "text", text


def _short(value: Any, limit: int = 70) -> str:
    text = json.dumps(value, ensure_ascii=False, sort_keys=True)
    if len(text) > limit:
        return text[: limit - 3] + "..."
    return text


# ---------------------------------------------------------------------------
# Fixtures and variable extraction
# ---------------------------------------------------------------------------


def _json_path_get(value: Any, path: str) -> Any:
    """Resolves a dotted JSON path (``record.id``, ``items.0.id``)."""
    current = value
    for part in path.split("."):
        if isinstance(current, dict):
            if part not in current:
                return _MISSING
            current = current[part]
        elif isinstance(current, list):
            try:
                index = int(part)
            except ValueError:
                return _MISSING
            if index < 0 or index >= len(current):
                return _MISSING
            current = current[index]
        else:
            return _MISSING
    return current


def extract_variables(
    response: Response,
    extract: Dict[str, str],
    variables: Dict[str, str],
    where: str,
) -> Optional[str]:
    """Stores values from a JSON response into ``variables``; returns an error."""
    if not extract:
        return None
    kind, parsed = parse_body(response, "json")
    if kind != "json":
        return "{}: cannot extract variables, response is {} (not JSON)".format(
            where, kind
        )
    for name, path in extract.items():
        found = _json_path_get(parsed, path)
        if found is _MISSING:
            return "{}: cannot extract {!r}: no value at {!r}".format(where, name, path)
        if found is None:
            return "{}: cannot extract {!r}: value at {!r} is null".format(
                where, name, path
            )
        if isinstance(found, (dict, list)):
            variables[name] = json.dumps(
                found, separators=(",", ":"), sort_keys=True
            )
        else:
            variables[name] = str(found)
    return None


class FixtureRunner:
    """Runs a file's fixture group once per server and caches its variables."""

    def __init__(self, timeout: float) -> None:
        self.timeout = timeout
        self._cache: Dict[Tuple[str, int], Tuple[Dict[str, str], Optional[str]]] = {}

    def run(
        self,
        fixtures: Tuple[Fixture, ...],
        group: int,
        base_url: str,
        builtins: Dict[str, str],
    ) -> Tuple[Dict[str, str], Optional[str]]:
        key = (base_url, group)
        cached = self._cache.get(key)
        if cached is not None:
            return cached

        variables: Dict[str, str] = dict(builtins)
        error: Optional[str] = None
        for step in fixtures:
            if step.pause_ms > 0:
                time.sleep(step.pause_ms / 1000.0)
            if not step.method:
                # Sleep-only fixture (e.g. waiting for the batched log writer).
                continue
            response = perform_request(base_url, step, self.timeout, variables)
            if response.error:
                error = "fixture {!r} failed: {}".format(step.name, response.error)
                break
            if response.status not in step.expect_status:
                body_text, _ = _decode_body(response.body)
                error = "fixture {!r}: expected status {}, got {} (body: {!r})".format(
                    step.name,
                    " or ".join(str(status) for status in step.expect_status),
                    response.status,
                    body_text[:300],
                )
                break
            extract_error = extract_variables(
                response, step.extract, variables, "fixture {!r}".format(step.name)
            )
            if extract_error:
                error = extract_error
                break

        result = (variables, error)
        self._cache[key] = result
        return result


def first_json_difference(
    oracle: Any, ferrobase: Any, path: str = "$"
) -> Optional[str]:
    """Returns a JSON-path style description of the first mismatch."""
    if type(oracle) is not type(ferrobase):
        return "{}: oracle={} ferrobase={}".format(
            path, _short(oracle), _short(ferrobase)
        )
    if isinstance(oracle, dict):
        missing = sorted(key for key in oracle if key not in ferrobase)
        extra = sorted(key for key in ferrobase if key not in oracle)
        if missing or extra:
            parts = []
            if missing:
                parts.append("missing in ferrobase: {}".format(", ".join(missing)))
            if extra:
                parts.append("extra in ferrobase: {}".format(", ".join(extra)))
            return "{}: {}".format(path, "; ".join(parts))
        for key in sorted(oracle):
            diff = first_json_difference(
                oracle[key], ferrobase[key], "{}.{}".format(path, key)
            )
            if diff:
                return diff
        return None
    if isinstance(oracle, list):
        if len(oracle) != len(ferrobase):
            return "{}: oracle length={} ferrobase length={}".format(
                path, len(oracle), len(ferrobase)
            )
        for index, (left, right) in enumerate(zip(oracle, ferrobase)):
            diff = first_json_difference(left, right, "{}[{}]".format(path, index))
            if diff:
                return diff
        return None
    if oracle != ferrobase:
        return "{}: oracle={} ferrobase={}".format(
            path, _short(oracle), _short(ferrobase)
        )
    return None


def _canonical_body(kind: str, value: Any) -> str:
    if kind == "json":
        return json.dumps(value, indent=2, sort_keys=True, ensure_ascii=False)
    if kind == "empty":
        return ""
    return str(value)


def _body_unified_diff(oracle_kind: str, oracle: Any, rust_kind: str, rust: Any) -> str:
    lines = difflib.unified_diff(
        _canonical_body(oracle_kind, oracle).splitlines(),
        _canonical_body(rust_kind, rust).splitlines(),
        fromfile="oracle",
        tofile="ferrobase",
        lineterm="",
    )
    return "\n".join(lines)


def compare_responses(
    case: Case, reference: Response, candidate: Response
) -> Tuple[List[Difference], Optional[str]]:
    """Compares oracle/reference and Ferrobase responses for one case."""
    diffs: List[Difference] = []

    if (
        case.expected_status is not None
        and reference.status != case.expected_status
    ):
        diffs.append(
            Difference(
                "oracle",
                "expected status {}, oracle returned {} (oracle drift?)".format(
                    case.expected_status, reference.status
                ),
            )
        )

    if reference.status != candidate.status:
        diffs.append(
            Difference(
                "status",
                "oracle={} ferrobase={}".format(
                    reference.status or "ERR", candidate.status or "ERR"
                ),
            )
        )

    for name in case.compare_headers:
        expected = normalize_header_value(name, reference.header(name))
        actual = normalize_header_value(name, candidate.header(name))
        if expected != actual:
            diffs.append(
                Difference(
                    "header:{}".format(name),
                    "oracle={} ferrobase={}".format(
                        format_header_value(expected), format_header_value(actual)
                    ),
                )
            )

    # Content-Length is only meaningful when both sides actually sent a body.
    if (
        case.compare_content_length
        and "content-length" not in case.compare_headers
        and case.method != "HEAD"
        and reference.body
        and candidate.body
    ):
        expected = normalize_header_value(
            "content-length", reference.header("content-length")
        )
        actual = normalize_header_value(
            "content-length", candidate.header("content-length")
        )
        if expected != actual:
            diffs.append(
                Difference(
                    "header:content-length",
                    "oracle={} ferrobase={}".format(
                        format_header_value(expected), format_header_value(actual)
                    ),
                )
            )

    body_diff: Optional[str] = None
    if case.compare_body != "none":
        oracle_kind, oracle_value = parse_body(reference, case.compare_body)
        rust_kind, rust_value = parse_body(candidate, case.compare_body)

        if oracle_kind == "json":
            oracle_value = normalize_body(oracle_value, case)
        if rust_kind == "json":
            rust_value = normalize_body(rust_value, case)

        if oracle_kind != rust_kind:
            diffs.append(
                Difference(
                    "body",
                    "oracle kind={} ferrobase kind={}".format(
                        oracle_kind, rust_kind
                    ),
                )
            )
            body_diff = _body_unified_diff(
                oracle_kind, oracle_value, rust_kind, rust_value
            )
        elif oracle_kind == "json":
            first = first_json_difference(oracle_value, rust_value)
            if first:
                diffs.append(Difference("body", first))
                body_diff = _body_unified_diff(
                    oracle_kind, oracle_value, rust_kind, rust_value
                )
        elif oracle_value != rust_value:
            diffs.append(Difference("body", "text bodies differ"))
            body_diff = _body_unified_diff(
                oracle_kind, oracle_value, rust_kind, rust_value
            )

    return diffs, body_diff


# ---------------------------------------------------------------------------
# Golden files
# ---------------------------------------------------------------------------


def golden_file_name(case: Case) -> str:
    if case.golden:
        return case.golden
    return re.sub(r"[^a-z0-9]+", "_", case.name.lower()).strip("_") + ".json"


def golden_path(directory: Path, case: Case) -> Path:
    return directory / golden_file_name(case)


def capture_goldens(
    cases: Sequence[Case],
    go_base: str,
    directory: Path,
    timeout: float,
    oracle_label: str,
    builtins: Optional[Dict[str, str]] = None,
    responses: Optional[Dict[str, Response]] = None,
) -> Tuple[int, Dict[str, Response]]:
    """Records the live Go oracle responses as golden files.

    Returns ``(exit_status, captured)`` where ``captured`` maps case names to
    the oracle response used for the golden file.  When the caller continues
    with a comparison run, these responses are reused as the reference so the
    stateful fixtures are not executed twice against the same servers.
    """
    directory.mkdir(parents=True, exist_ok=True)
    fixtures = FixtureRunner(timeout)
    variables: Dict[str, str] = dict(builtins or {})
    failures = 0
    for case in cases:
        fixture_vars, fixture_error = fixtures.run(
            case.fixtures, case.fixture_group, go_base, builtins or {}
        )
        if fixture_error:
            print(
                "error: could not capture {}: {}".format(case.name, fixture_error),
                file=sys.stderr,
            )
            for name, value in fixture_vars.items():
                variables.setdefault(name, value)
            failures += 1
            continue
        variables.update(fixture_vars)

        response = perform_request(go_base, case, timeout, variables)
        path = golden_path(directory, case)
        if response.error:
            print(
                "error: could not capture {}: {}".format(case.name, response.error),
                file=sys.stderr,
            )
            failures += 1
            continue
        extract_error = extract_variables(
            response, case.extract, variables, "case {!r}".format(case.name)
        )
        if extract_error:
            print(
                "error: could not capture {}: {}".format(case.name, extract_error),
                file=sys.stderr,
            )
            failures += 1
            continue

        if responses is not None:
            responses[case.name] = response

        text, _ = _decode_body(response.body)
        headers = {
            name: values
            for name, values in sorted(response.headers.items())
            if name not in VOLATILE_HEADERS and name not in TRANSPORT_HEADERS
        }
        captured_at = (
            datetime.datetime.now(datetime.timezone.utc)
            .replace(microsecond=0)
            .isoformat()
            .replace("+00:00", "Z")
        )
        record = {
            "schema": 1,
            "case": case.name,
            "description": case.description,
            "request": {
                "method": case.method,
                "path": case.path,
                "headers": case.headers,
            },
            "response": {
                "status": response.status,
                "headers": headers,
                "body_text": text,
            },
            "captured_at": captured_at,
            "oracle_label": oracle_label,
            "generated_by": "tests/compat/diff_api.py --capture-golden",
        }

        # Keep the file (and its captured_at) stable when only the timestamp
        # would change.
        if path.is_file():
            try:
                previous = json.loads(path.read_text(encoding="utf-8"))
            except (OSError, json.JSONDecodeError):
                previous = None
            if (
                isinstance(previous, dict)
                and previous.get("request") == record["request"]
                and previous.get("response") == record["response"]
                and previous.get("description") == record["description"]
                and previous.get("oracle_label") == record["oracle_label"]
            ):
                print("unchanged {} -> {}".format(case.name, path))
                continue

        path.write_text(
            json.dumps(record, indent=2, sort_keys=True) + "\n", encoding="utf-8"
        )
        print("captured {} -> {}".format(case.name, path))
    captured = responses if responses is not None else {}
    if failures:
        print(
            "error: {} golden capture(s) failed".format(failures), file=sys.stderr
        )
        return 1, captured
    print("captured {} golden response(s) in {}".format(len(cases), directory))
    return 0, captured


def load_golden(path: Path, case: Case) -> Response:
    """Loads a golden file as a reference response."""
    data = _load_json(path)
    try:
        response = data["response"]
        status = int(response["status"])
        raw_headers = response.get("headers") or {}
        headers: Dict[str, List[str]] = {}
        for name, values in raw_headers.items():
            if isinstance(values, str):
                headers[name.lower()] = [values]
            elif isinstance(values, list):
                headers[name.lower()] = [str(value) for value in values]
            else:
                raise CaseError(
                    "{}: header {!r} has an invalid value".format(path, name)
                )
        body_text = response.get("body_text", "")
        if not isinstance(body_text, str):
            raise CaseError("{}: 'response.body_text' must be a string".format(path))
        return Response(
            status=status,
            headers=headers,
            body=body_text.encode("utf-8"),
        )
    except (KeyError, TypeError, ValueError) as err:
        raise CaseError(
            "{}: invalid golden file for case {}: {}".format(path, case.name, err)
        ) from err


# ---------------------------------------------------------------------------
# Runner and reporting
# ---------------------------------------------------------------------------


def evaluate(
    case: Case,
    reference: Response,
    candidate: Response,
    diffs: List[Difference],
    allow_xpass: bool,
) -> CaseResult:
    if reference.error:
        return CaseResult(
            case=case,
            reference=reference,
            candidate=candidate,
            diffs=diffs,
            outcome="FAIL",
            note="oracle request failed: {}".format(reference.error),
        )
    if candidate.error:
        return CaseResult(
            case=case,
            reference=reference,
            candidate=candidate,
            diffs=diffs,
            outcome="FAIL",
            note="Ferrobase request failed: {}".format(candidate.error),
        )

    if not diffs:
        if case.xfail:
            outcome = "XPASS"
            note = (
                "unexpected pass: Ferrobase now matches the oracle; "
                "remove the xfail marker for this case"
            )
            if allow_xpass:
                outcome = "XFAIL"
                note = "xfail marker is stale (allowed by --allow-xpass)"
            return CaseResult(case, reference, candidate, diffs, outcome, note)
        return CaseResult(case, reference, candidate, diffs, "PASS")

    if case.xfail:
        allowed = case.xfail.get("expected_diff_kinds")
        if allowed:
            unexpected = [diff for diff in diffs if diff.kind not in allowed]
            if unexpected:
                return CaseResult(
                    case,
                    reference,
                    candidate,
                    diffs,
                    "FAIL",
                    note=(
                        "xfail expected only {}; unexpected difference: {}".format(
                            ", ".join(allowed), unexpected[0].kind
                        )
                    ),
                )
        return CaseResult(case, reference, candidate, diffs, "XFAIL")

    return CaseResult(
        case,
        reference,
        candidate,
        diffs,
        "FAIL",
        body_diff=None,
    )


def _status_column(result: CaseResult) -> str:
    reference = (
        "ERR" if result.reference.error else str(result.reference.status)
    )
    candidate = (
        "ERR" if result.candidate.error else str(result.candidate.status)
    )
    return "{}/{}".format(reference, candidate)


def _first_diff(result: CaseResult) -> str:
    if result.note:
        return result.note
    if not result.diffs:
        return "-"
    diff = result.diffs[0]
    text = "{}: {}".format(diff.kind, diff.message)
    if len(text) > 96:
        text = text[:93] + "..."
    return text


def print_table(results: Sequence[CaseResult], verbose: bool) -> None:
    print()
    print("{:<7} {:<32} {:<11} {}".format("RESULT", "CASE", "ORACLE/RUST", "FIRST DIFF"))
    print("{:<7} {:<32} {:<11} {}".format("-" * 7, "-" * 32, "-" * 11, "-" * 10))
    for result in results:
        print(
            "{:<7} {:<32} {:<11} {}".format(
                result.outcome,
                result.case.name,
                _status_column(result),
                _first_diff(result),
            )
        )

    detailed = [
        result
        for result in results
        if result.outcome in ("FAIL", "XPASS")
        or (verbose and result.outcome == "XFAIL")
    ]
    for result in detailed:
        print()
        print("--- {} ({}) ---".format(result.case.name, result.outcome))
        if result.case.description:
            print("    {}".format(result.case.description))
        request_line = "    {} {}".format(result.case.method, result.case.path)
        if result.case.headers:
            request_line += " (headers: {})".format(
                ", ".join(
                    "{}={}".format(key, value)
                    for key, value in sorted(result.case.headers.items())
                )
            )
        print(request_line)
        if result.note:
            print("    note: {}".format(result.note))
        for diff in result.diffs:
            print("    - {}: {}".format(diff.kind, diff.message))
        if result.body_diff:
            print()
            for line in result.body_diff.splitlines():
                print("    " + line)

    known = [result for result in results if result.outcome == "XFAIL"]
    if known:
        print()
        print("Known differences (xfail):")
        for result in known:
            print("  {}: {}".format(result.case.name, result.case.xfail["reason"]))
            kinds = result.case.xfail.get("expected_diff_kinds")
            if kinds:
                print("    expected diff kinds: {}".format(", ".join(kinds)))


def summarize(results: Sequence[CaseResult]) -> int:
    counts: Dict[str, int] = {}
    for result in results:
        counts[result.outcome] = counts.get(result.outcome, 0) + 1

    failed = counts.get("FAIL", 0) + counts.get("XPASS", 0)
    skipped = counts.get("SKIP", 0)
    print()
    print(
        "{} case(s): {} passed, {} failed, {} xfail, {} skipped".format(
            len(results),
            counts.get("PASS", 0),
            failed,
            counts.get("XFAIL", 0),
            skipped,
        )
    )
    return 1 if failed else 0


def run(args: argparse.Namespace) -> int:
    case_paths: List[Path]
    if args.case_file:
        case_paths = [Path(path).expanduser().resolve() for path in args.case_file]
    else:
        case_paths = discover_case_files(Path(args.cases).expanduser().resolve())

    cases = load_cases(case_paths)
    if args.only:
        cases = [
            case
            for case in cases
            if any(selector in case.name for selector in args.only)
        ]
        if not cases:
            raise CaseError(
                "no case matched --only {}".format(", ".join(args.only))
            )

    builtins = {
        "su_email": args.superuser_email,
        "su_password": args.superuser_password,
    }

    captured: Dict[str, Response] = {}
    if args.capture_golden:
        directory = Path(args.capture_golden).expanduser().resolve()
        status, captured = capture_goldens(
            cases,
            args.go,
            directory,
            args.timeout,
            args.oracle_label,
            builtins,
            captured,
        )
        if status or args.capture_only:
            return status

    reference_mode = "golden" if args.golden else "oracle"
    golden_dir = (
        Path(args.golden).expanduser().resolve() if args.golden else None
    )

    fixtures = FixtureRunner(args.timeout)
    oracle_vars: Dict[str, str] = dict(builtins)
    rust_vars: Dict[str, str] = dict(builtins)

    def side_request(
        case: Case, base_url: str, variables: Dict[str, str]
    ) -> Response:
        fixture_vars, fixture_error = fixtures.run(
            case.fixtures, case.fixture_group, base_url, builtins
        )
        if fixture_error:
            return Response(0, {}, b"", error=fixture_error)
        variables.update(fixture_vars)
        response = perform_request(base_url, case, args.timeout, variables)
        if response.error:
            return response
        extract_error = extract_variables(
            response, case.extract, variables, "case {!r}".format(case.name)
        )
        if extract_error:
            return Response(
                response.status, response.headers, response.body, error=extract_error
            )
        return response

    results: List[CaseResult] = []
    for case in cases:
        if reference_mode == "golden":
            assert golden_dir is not None
            path = golden_path(golden_dir, case)
            if not path.is_file():
                results.append(
                    CaseResult(
                        case=case,
                        reference=Response(0, {}, b""),
                        candidate=Response(0, {}, b""),
                        diffs=[],
                        outcome="SKIP",
                        note="no golden file at {}".format(path),
                    )
                )
                continue
            reference = load_golden(path, case)
            extract_error = extract_variables(
                reference,
                case.extract,
                oracle_vars,
                "golden for {!r}".format(case.name),
            )
            if extract_error:
                reference = Response(
                    reference.status,
                    reference.headers,
                    reference.body,
                    error=extract_error,
                )
        elif case.name in captured:
            # Reuse the response captured moments ago instead of replaying the
            # fixtures (stateful setups may not be idempotent).
            reference = captured[case.name]
        else:
            reference = side_request(case, args.go, oracle_vars)

        candidate = side_request(case, args.rust, rust_vars)
        diffs, body_diff = compare_responses(case, reference, candidate)
        result = evaluate(case, reference, candidate, diffs, args.allow_xpass)
        if result.diffs:
            result.body_diff = body_diff
        results.append(result)

    print_table(results, args.verbose)
    return summarize(results)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="diff_api.py",
        description=(
            "Differential contract runner: replay HTTP cases against the Go "
            "PocketBase oracle and the Rust Ferrobase server, then diff "
            "status, selected headers and JSON bodies."
        ),
        epilog=(
            "Example: python3 tests/compat/diff_api.py "
            "--go http://127.0.0.1:18090 --rust http://127.0.0.1:18091"
        ),
    )
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument(
        "--go",
        metavar="URL",
        help="base URL of the live Go PocketBase oracle",
    )
    source.add_argument(
        "--golden",
        nargs="?",
        const=str(DEFAULT_GOLDEN_DIR),
        metavar="DIR",
        help=(
            "compare Ferrobase against captured golden files instead of a live "
            "oracle (default: tests/compat/golden)"
        ),
    )
    parser.add_argument(
        "--rust",
        metavar="URL",
        required=True,
        help="base URL of the Ferrobase server",
    )
    parser.add_argument(
        "--cases",
        metavar="DIR",
        default=str(DEFAULT_CASES_DIR),
        help="directory with *.json case files (default: tests/compat/cases)",
    )
    parser.add_argument(
        "--case-file",
        action="append",
        metavar="FILE",
        help="load this case file instead of --cases (repeatable)",
    )
    parser.add_argument(
        "--capture-golden",
        nargs="?",
        const=str(DEFAULT_GOLDEN_DIR),
        metavar="DIR",
        help=(
            "capture the live oracle responses into golden files "
            "(default: tests/compat/golden)"
        ),
    )
    parser.add_argument(
        "--capture-only",
        action="store_true",
        help="capture goldens and exit without running the comparison",
    )
    parser.add_argument(
        "--oracle-label",
        default="PocketBase Go oracle",
        help="label stored in captured golden files",
    )
    parser.add_argument(
        "--superuser-email",
        default="compat@example.com",
        help=(
            "superuser email seeded by scripts/compat/oracle.sh and exposed to "
            "fixtures as ${su_email} (default: compat@example.com)"
        ),
    )
    parser.add_argument(
        "--superuser-password",
        default="compat-pass-123",
        help=(
            "superuser password seeded by scripts/compat/oracle.sh and exposed to "
            "fixtures as ${su_password} (default: compat-pass-123)"
        ),
    )
    parser.add_argument(
        "--only",
        action="append",
        metavar="SUBSTR",
        help="run only cases whose name contains SUBSTR (repeatable)",
    )
    parser.add_argument(
        "--timeout",
        type=float,
        default=5.0,
        metavar="SECONDS",
        help="per-request timeout (default: 5)",
    )
    parser.add_argument(
        "--verbose",
        action="store_true",
        help="print unified body diffs and details for xfail cases",
    )
    parser.add_argument(
        "--allow-xpass",
        action="store_true",
        help="do not fail when an xfail case unexpectedly passes",
    )
    return parser


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    if args.capture_only and not args.capture_golden:
        parser.error("--capture-only requires --capture-golden")
    if args.capture_golden and not args.go:
        parser.error("--capture-golden requires --go (a live oracle)")
    if args.timeout <= 0:
        parser.error("--timeout must be greater than zero")
    if not args.superuser_email or not args.superuser_password:
        parser.error("--superuser-email and --superuser-password must not be empty")

    try:
        return run(args)
    except CaseError as err:
        print("error: {}".format(err), file=sys.stderr)
        return 2
    except KeyboardInterrupt:
        print("interrupted", file=sys.stderr)
        return 130


if __name__ == "__main__":
    sys.exit(main())