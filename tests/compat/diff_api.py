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

_ID_RE = re.compile(r"^[a-z0-9]{15}$")
_TIMESTAMP_RE = re.compile(
    r"^\d{4}-\d{2}-\d{2}[ T]\d{2}:\d{2}:\d{2}(?:\.\d{1,6})?Z$"
)
_JWT_RE = re.compile(r"^[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]+$")


class CaseError(ValueError):
    """Raised when a case file or the CLI arguments are invalid."""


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
    body: Optional[bytes]
    expected_status: Optional[int]
    compare_headers: Tuple[str, ...]
    compare_body: str
    normalize_keys: Tuple[str, ...]
    normalizers: Tuple[str, ...]
    xfail: Optional[Dict[str, Any]]
    golden: Optional[str]
    description: str
    source: str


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


def _encode_request_body(raw: Any, headers: Dict[str, str]) -> Optional[bytes]:
    """Encodes a case body, adding a JSON content-type for non-string bodies."""
    if raw is None:
        return None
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


def _case_from_dict(
    entry: Dict[str, Any],
    source: str,
    index: int,
    defaults: Dict[str, Any],
) -> Case:
    where = "{}[{}]".format(source, index)
    if not isinstance(entry, dict):
        raise CaseError("{}: case must be an object".format(where))

    merged: Dict[str, Any] = dict(defaults)
    merged.update(entry)

    name = merged.get("name")
    if not isinstance(name, str) or not name.strip():
        raise CaseError("{}: 'name' is required".format(where))

    method = merged.get("method")
    if not isinstance(method, str) or not method.strip():
        raise CaseError("{} ({}): 'method' is required".format(where, name))
    method = method.strip().upper()

    path = merged.get("path")
    if not isinstance(path, str) or not path.startswith("/"):
        raise CaseError("{} ({}): 'path' must start with '/'".format(where, name))

    headers_raw = merged.get("headers") or {}
    if not isinstance(headers_raw, dict):
        raise CaseError("{} ({}): 'headers' must be an object".format(where, name))
    headers: Dict[str, str] = {}
    for key, value in headers_raw.items():
        if not isinstance(key, str) or not isinstance(value, str):
            raise CaseError(
                "{} ({}): headers must map strings to strings".format(where, name)
            )
        headers[key] = value

    body = _encode_request_body(merged.get("body"), headers)

    expected_status = merged.get("expected_status")
    if expected_status is not None and (
        isinstance(expected_status, bool) or not isinstance(expected_status, int)
    ):
        raise CaseError(
            "{} ({}): 'expected_status' must be an integer".format(where, name)
        )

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
            "{} ({}): 'compare_body' must be one of {}".format(
                where, name, ", ".join(_JSON_BODY_MODES)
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

    xfail = _parse_xfail(merged.get("xfail"), where)

    golden = merged.get("golden")
    if golden is not None and (not isinstance(golden, str) or not golden):
        raise CaseError("{} ({}): 'golden' must be a file name".format(where, name))

    description = merged.get("description", "")
    if not isinstance(description, str):
        raise CaseError("{} ({}): 'description' must be a string".format(where, name))

    return Case(
        name=name.strip(),
        method=method,
        path=path,
        headers=headers,
        body=body,
        expected_status=expected_status,
        compare_headers=compare_headers,
        compare_body=compare_body,
        normalize_keys=normalize_keys,
        normalizers=normalizers,
        xfail=xfail,
        golden=golden,
        description=description,
        source=source,
    )


def load_cases(paths: Sequence[Path]) -> List[Case]:
    """Loads and validates all cases from ``paths`` (JSON files, in order)."""
    cases: List[Case] = []
    seen: Dict[str, str] = {}

    for path in paths:
        data = _load_json(path)
        if isinstance(data, dict):
            defaults = data.get("defaults") or {}
            if not isinstance(defaults, dict):
                raise CaseError("{}: 'defaults' must be an object".format(path))
            raw_cases = data.get("cases")
            if raw_cases is None:
                raise CaseError("{}: missing 'cases' list".format(path))
        else:
            defaults = {}
            raw_cases = data

        if not isinstance(raw_cases, list):
            raise CaseError("{}: 'cases' must be a list".format(path))

        for index, entry in enumerate(raw_cases):
            case = _case_from_dict(entry, str(path), index, defaults)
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


def perform_request(base_url: str, case: Case, timeout: float) -> Response:
    """Executes one case; transport failures become ``Response.error``."""
    url = base_url.rstrip("/") + case.path
    request = urllib.request.Request(url, data=case.body, method=case.method)
    for name, value in case.headers.items():
        request.add_header(name, value)

    try:
        with _OPENER.open(request, timeout=timeout) as raw:
            body = b"" if case.method == "HEAD" else raw.read()
            return Response(
                status=raw.status,
                headers=canonical_headers(raw.headers),
                body=body,
            )
    except urllib.error.HTTPError as err:
        body = b"" if case.method == "HEAD" else err.read()
        return Response(
            status=err.code,
            headers=canonical_headers(err.headers),
            body=body,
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
        "content-length" not in case.compare_headers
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
) -> int:
    """Records the live Go oracle responses as golden files."""
    directory.mkdir(parents=True, exist_ok=True)
    failures = 0
    for case in cases:
        response = perform_request(go_base, case, timeout)
        path = golden_path(directory, case)
        if response.error:
            print(
                "error: could not capture {}: {}".format(case.name, response.error),
                file=sys.stderr,
            )
            failures += 1
            continue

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
    if failures:
        print(
            "error: {} golden capture(s) failed".format(failures), file=sys.stderr
        )
        return 1
    print("captured {} golden response(s) in {}".format(len(cases), directory))
    return 0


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

    if args.capture_golden:
        directory = Path(args.capture_golden).expanduser().resolve()
        status = capture_goldens(
            cases, args.go, directory, args.timeout, args.oracle_label
        )
        if status or args.capture_only:
            return status

    reference_mode = "golden" if args.golden else "oracle"
    golden_dir = (
        Path(args.golden).expanduser().resolve() if args.golden else None
    )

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
        else:
            reference = perform_request(args.go, case, args.timeout)

        candidate = perform_request(args.rust, case, args.timeout)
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