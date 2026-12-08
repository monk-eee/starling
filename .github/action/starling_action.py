"""Portable Python 3 stdlib installer and runner for the Starling GitHub Action."""

from __future__ import annotations

from dataclasses import dataclass
import hashlib
import hmac
import json
import math
import os
from pathlib import Path, PurePosixPath
import platform
import re
import secrets
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
from typing import Any, Callable
import urllib.error
import urllib.parse
import urllib.request

DEFAULT_REPO = "monk-eee/starling"
DEFAULT_VERSION = "0.7.0"
USER_AGENT = "starling-github-action"
VALID_COMMANDS = ("setup", "check", "run")

TARGET_MAP: dict[tuple[str, str], str] = {
    ("linux", "x64"): "x86_64-unknown-linux-gnu",
    ("linux", "x86_64"): "x86_64-unknown-linux-gnu",
    ("linux", "amd64"): "x86_64-unknown-linux-gnu",
    ("linux", "arm64"): "aarch64-unknown-linux-gnu",
    ("linux", "aarch64"): "aarch64-unknown-linux-gnu",
    ("macos", "x64"): "x86_64-apple-darwin",
    ("macos", "x86_64"): "x86_64-apple-darwin",
    ("macos", "amd64"): "x86_64-apple-darwin",
    ("macos", "arm64"): "aarch64-apple-darwin",
    ("macos", "aarch64"): "aarch64-apple-darwin",
    ("darwin", "x64"): "x86_64-apple-darwin",
    ("darwin", "x86_64"): "x86_64-apple-darwin",
    ("darwin", "amd64"): "x86_64-apple-darwin",
    ("darwin", "arm64"): "aarch64-apple-darwin",
    ("darwin", "aarch64"): "aarch64-apple-darwin",
}

VERSION_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+$")
REPO_RE = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")
CHECKSUM_LINE_RE = re.compile(r"^([0-9a-fA-F]{64})[ \t]+\*?(?:\./)?([^\s/]+)$")
WINDOWS_DRIVE_RE = re.compile(r"^[A-Za-z]:")
CONTRACT_UNITS = {
    "error_rate": "%", "p95": "ms", "p99": "ms", "min_requests": "requests",
    "throughput": "req/s", "initialize_success_rate": "%",
    "protocol_violations": "violations", "tool_error_rate": "%",
}
# Comparison field, display label, unit, optional regression check.
COMPARISON_METRICS = (
    ("p50_ms", "p50", " ms", "p50_regression"),
    ("p95_ms", "p95", " ms", "p95_regression"),
    ("p99_ms", "p99", " ms", "p99_regression"),
    ("throughput_rps", "throughput", " req/s", "throughput_drop"),
    ("error_rate_pct", "error_rate", "%", "error_rate_increase"),
    ("protocol_violations", "protocol_violations", "", "protocol_violations_increase"),
    ("tool_error_rate_pct", "tool_error_rate", "%", "tool_error_rate_increase"),
    ("initialize_success_rate_pct", "initialize_success_rate", "%", None),
)
# The CLI normalizes thresholds, including compound humantime durations.
DURATION_PART = r"[0-9]+(?:years?|months?|days?|h|m|s|ms|us|\u00b5s|ns)"
CONTRACT_LIMIT_RE = re.compile(
    rf"(?:<=?|>=?|==) (?:[0-9]+(?:\.[0-9]+)?(?:%| req/s)?|{DURATION_PART}(?: {DURATION_PART})*)"
)


class ActionError(ValueError):
    """Action configuration, download, verification, or execution error."""


@dataclass(frozen=True)
class ActionInputs:
    version: str = DEFAULT_VERSION
    command: str = "setup"
    url: str = ""
    config: str = ""
    endpoint: str = ""
    protocol: str = ""
    all_protocols: bool = False
    demo: bool = False
    require_assert: bool = False
    baseline: str = ""
    upstream_conformance: str = ""
    duration: str = ""
    report: str = ""
    report_format: str = ""
    summary: bool = True
    github_token: str = ""


class _SafeRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Allow only HTTPS redirects and strip Authorization across host changes."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        resolved = urllib.parse.urljoin(req.full_url, newurl)
        parsed_new = urllib.parse.urlparse(resolved)
        if parsed_new.scheme.lower() != "https":
            raise ActionError(f"Refusing non-HTTPS redirect to {resolved!r}")
        new_req = super().redirect_request(req, fp, code, msg, headers, newurl)
        if new_req is None:
            return None
        parsed_old = urllib.parse.urlparse(req.full_url)
        if (parsed_old.hostname or "").lower() != (parsed_new.hostname or "").lower():
            for key in list(new_req.headers.keys()):
                if key.lower() == "authorization":
                    del new_req.headers[key]
            for key in list(new_req.unredirected_hdrs.keys()):
                if key.lower() == "authorization":
                    del new_req.unredirected_hdrs[key]
        return new_req


def _build_opener() -> urllib.request.OpenerDirector:
    return urllib.request.build_opener(_SafeRedirectHandler())


def parse_bool(raw: str | None, name: str, *, default: bool = False) -> bool:
    if raw is None or not raw.strip():
        return default
    lowered = raw.strip().lower()
    if lowered == "true":
        return True
    if lowered == "false":
        return False
    raise ActionError(f"Invalid boolean value for '{name}': {raw!r} (expected 'true' or 'false')")


def load_inputs(env: dict[str, str] | None = None) -> ActionInputs:
    source = os.environ if env is None else env
    return ActionInputs(
        version=(source.get("INPUT_VERSION") or DEFAULT_VERSION).strip(),
        command=(source.get("INPUT_COMMAND") or "setup").strip().lower(),
        url=(source.get("INPUT_URL") or "").strip(),
        config=(source.get("INPUT_CONFIG") or "").strip(),
        endpoint=(source.get("INPUT_ENDPOINT") or "").strip(),
        protocol=(source.get("INPUT_PROTOCOL") or "").strip(),
        all_protocols=parse_bool(source.get("INPUT_ALL_PROTOCOLS"), "all-protocols", default=False),
        demo=parse_bool(source.get("INPUT_DEMO"), "demo", default=False),
        require_assert=parse_bool(source.get("INPUT_ASSERT"), "assert"),
        baseline=source.get("INPUT_BASELINE", ""),
        upstream_conformance=source.get("INPUT_UPSTREAM_CONFORMANCE", ""),
        duration=(source.get("INPUT_DURATION") or "").strip(),
        report=(source.get("INPUT_REPORT") or "").strip(),
        report_format=(source.get("INPUT_FORMAT") or "").strip(),
        summary=parse_bool(source.get("INPUT_SUMMARY"), "summary", default=True),
        github_token=(source.get("INPUT_GITHUB_TOKEN") or "").strip(),
    )


def validate_repo(repo: str) -> str:
    if not REPO_RE.fullmatch(repo) or ".." in repo.split("/"):
        raise ActionError(f"Invalid GitHub repository {repo!r}: expected 'owner/name'")
    return repo


def resolve_target(runner_os: str | None = None, runner_arch: str | None = None) -> str:
    os_name = (runner_os or os.environ.get("RUNNER_OS") or platform.system()).strip()
    arch_name = (runner_arch or os.environ.get("RUNNER_ARCH") or platform.machine()).strip()
    target = TARGET_MAP.get((os_name.lower(), arch_name.lower()))
    if target is None:
        supported = ", ".join(sorted(set(TARGET_MAP.values())))
        raise ActionError(
            f"Unsupported runner platform: OS={os_name!r}, ARCH={arch_name!r}. "
            f"Prebuilt Starling release tarballs support: {supported}. "
            "On Windows or other platforms, install from crates.io with "
            "`cargo install --locked starling-flock`."
        )
    return target


def normalize_version(raw: str) -> str:
    cleaned = raw.strip()
    if not cleaned:
        raise ActionError("Version cannot be empty; use e.g. '0.7.0', 'v0.7.0', or 'latest'")
    if cleaned.startswith("v"):
        cleaned = cleaned[1:]
    if not VERSION_RE.fullmatch(cleaned):
        raise ActionError(
            f"Invalid Starling release version {raw!r}: expected MAJOR.MINOR.PATCH "
            "(optionally prefixed with 'v') or 'latest'"
        )
    return cleaned


def _http_headers(token: str = "", *, accept: str | None = None) -> dict[str, str]:
    headers = {"User-Agent": USER_AGENT}
    if accept:
        headers["Accept"] = accept
    if token:
        headers["Authorization"] = f"Bearer {token}"
    return headers


def fetch_latest_release_json(repo: str = DEFAULT_REPO, token: str = "") -> dict[str, Any]:
    validate_repo(repo)
    url = f"https://api.github.com/repos/{repo}/releases/latest"
    headers = _http_headers(token, accept="application/vnd.github+json")
    headers["X-GitHub-Api-Version"] = "2022-11-28"
    req = urllib.request.Request(url, headers=headers)
    opener = _build_opener()
    try:
        with opener.open(req, timeout=30) as resp:
            return json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as exc:
        raise ActionError(
            f"Failed to resolve latest Starling release from {url}: HTTP {exc.code}"
        ) from exc
    except (urllib.error.URLError, json.JSONDecodeError, OSError) as exc:
        raise ActionError(f"Failed to resolve latest Starling release: {exc}") from exc


def resolve_version(
    raw: str,
    *,
    repo: str = DEFAULT_REPO,
    token: str = "",
    fetch_latest: Callable[[str, str], dict[str, Any]] | None = None,
) -> str:
    cleaned = raw.strip()
    if cleaned.lower() == "latest":
        fetcher = fetch_latest or fetch_latest_release_json
        payload = fetcher(repo, token)
        tag = payload.get("tag_name") if isinstance(payload, dict) else None
        if not isinstance(tag, str) or not tag.strip():
            raise ActionError("GitHub Releases API response did not contain a valid 'tag_name'")
        return normalize_version(tag)
    return normalize_version(cleaned)


def download_file(url: str, dest: Path, *, token: str = "", timeout: int = 60) -> Path:
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme.lower() != "https":
        raise ActionError(f"Refusing non-HTTPS download URL: {url!r}")
    req = urllib.request.Request(url, headers=_http_headers(token))
    opener = _build_opener()
    dest.parent.mkdir(parents=True, exist_ok=True)
    try:
        with opener.open(req, timeout=timeout) as resp, dest.open("wb") as out:
            shutil.copyfileobj(resp, out, length=64 * 1024)
    except urllib.error.HTTPError as exc:
        raise ActionError(f"Failed to download {url}: HTTP {exc.code}") from exc
    except (urllib.error.URLError, OSError) as exc:
        raise ActionError(f"Failed to download {url}: {exc}") from exc
    return dest


def parse_sha256sums(text: str) -> dict[str, str]:
    """Parse SHA256SUMS.txt into a filename -> lowercase sha256 digest map."""
    checksums: dict[str, str] = {}
    for line_no, raw_line in enumerate(text.splitlines(), start=1):
        line = raw_line.strip()
        if not line:
            continue
        match = CHECKSUM_LINE_RE.fullmatch(line)
        if not match:
            raise ActionError(f"Malformed SHA256SUMS.txt line {line_no}: {raw_line!r}")
        digest, filename = match.group(1).lower(), match.group(2)
        if filename in checksums:
            raise ActionError(f"Duplicate SHA256SUMS.txt entry for {filename!r} on line {line_no}")
        checksums[filename] = digest
    return checksums


def lookup_checksum(text: str, filename: str) -> str:
    checksums = parse_sha256sums(text)
    digest = checksums.get(filename)
    if digest is None:
        raise ActionError(f"SHA256SUMS.txt does not contain an entry for {filename!r}")
    return digest


def verify_sha256(file_path: Path, expected_digest: str) -> str:
    if not re.fullmatch(r"[0-9a-fA-F]{64}", expected_digest):
        raise ActionError(f"Invalid expected SHA-256 digest: {expected_digest!r}")
    hasher = hashlib.sha256()
    with file_path.open("rb") as handle:
        while chunk := handle.read(64 * 1024):
            hasher.update(chunk)
    actual = hasher.hexdigest().lower()
    expected = expected_digest.lower()
    if not hmac.compare_digest(actual, expected):
        raise ActionError(
            f"SHA-256 checksum mismatch for {file_path.name}: expected {expected}, got {actual}"
        )
    return actual


def _validate_tar_member(member: tarfile.TarInfo) -> PurePosixPath:
    raw_name = member.name
    if not raw_name or "\x00" in raw_name:
        raise ActionError(f"Unsafe tar member name: {raw_name!r}")
    if raw_name.startswith(("/", "\\")) or WINDOWS_DRIVE_RE.match(raw_name):
        raise ActionError(f"Unsafe absolute path in tarball: {raw_name!r}")
    normalized = raw_name.replace("\\", "/")
    posix = PurePosixPath(normalized)
    if posix.is_absolute() or ".." in posix.parts:
        raise ActionError(f"Unsafe path traversal in tarball: {raw_name!r}")
    if member.issym() or member.islnk():
        raise ActionError(f"Refusing link entry in tarball: {raw_name!r}")
    if not (member.isreg() or member.isdir()):
        raise ActionError(f"Refusing non-regular entry in tarball: {raw_name!r}")
    return posix


def safe_extract_binary(
    tarball_path: Path,
    dest_dir: Path,
    *,
    binary_name: str = "starling",
) -> Path:
    """Validate every member in the tarball and extract only the regular binary file."""
    dest_dir.mkdir(parents=True, exist_ok=True)
    try:
        with tarfile.open(tarball_path, mode="r:gz") as archive:
            members = archive.getmembers()
            target_member: tarfile.TarInfo | None = None
            for member in members:
                posix = _validate_tar_member(member)
                if posix.parts == (binary_name,):
                    if not member.isreg():
                        raise ActionError(f"Tarball entry {binary_name!r} is not a regular file")
                    if target_member is not None:
                        raise ActionError(f"Tarball contains duplicate {binary_name!r} entries")
                    if member.size <= 0:
                        raise ActionError(f"Tarball entry {binary_name!r} is empty")
                    target_member = member

            if target_member is None:
                raise ActionError(f"Tarball did not contain top-level {binary_name!r} binary")

            extracted = archive.extractfile(target_member)
            if extracted is None:
                raise ActionError(f"Could not read {binary_name!r} from tarball")

            tmp_fd, tmp_name = tempfile.mkstemp(prefix=f".{binary_name}.", dir=str(dest_dir))
            tmp_path = Path(tmp_name)
            try:
                with os.fdopen(tmp_fd, "wb") as out, extracted:
                    shutil.copyfileobj(extracted, out, length=64 * 1024)
                os.chmod(tmp_path, 0o755)
                final_path = dest_dir / binary_name
                os.replace(tmp_path, final_path)
                return final_path
            except Exception:
                tmp_path.unlink(missing_ok=True)
                raise
    except (tarfile.TarError, EOFError, OSError) as exc:
        raise ActionError(f"Failed to extract {tarball_path.name}: {exc}") from exc


def sanitized_child_env(env: dict[str, str] | None = None) -> dict[str, str]:
    source = os.environ if env is None else env
    return {k: v for k, v in source.items() if not k.startswith("INPUT_")}


def verify_installed_binary(
    binary_path: Path,
    expected_version: str,
    *,
    env: dict[str, str] | None = None,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> str:
    result = runner(
        [str(binary_path), "--version"],
        shell=False,
        check=False,
        capture_output=True,
        text=True,
        timeout=30,
        env=sanitized_child_env(env),
    )
    actual = (result.stdout or "").strip()
    expected = f"starling {expected_version}"
    if result.returncode != 0 or actual != expected:
        stderr = (result.stderr or "").strip()
        raise ActionError(
            f"Installed binary verification failed: expected {expected!r} (exit 0), "
            f"got {actual!r} (exit {result.returncode})"
            + (f": {stderr}" if stderr else "")
        )
    return actual


def resolve_report_path(
    command: str,
    raw_report: str,
    runner_temp: str | Path | None = None,
) -> Path | None:
    if command == "setup":
        return None
    if raw_report.strip():
        return Path(raw_report.strip())
    temp_root = Path(runner_temp) if runner_temp else Path(tempfile.gettempdir())
    base = temp_root / "starling-report"
    stamp = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())
    for _ in range(16):
        candidate = base / f"{command}-{stamp}-{secrets.token_hex(4)}"
        if not candidate.exists():
            return candidate
    raise ActionError(f"Could not allocate a fresh report directory under {base}")


def validate_and_build_argv(
    binary_path: Path,
    inputs: ActionInputs,
    report_path: Path | None,
) -> list[str] | None:
    command = inputs.command
    if command not in VALID_COMMANDS:
        raise ActionError(
            f"Unsupported command {command!r}: choose one of {', '.join(VALID_COMMANDS)}"
        )
    if inputs.require_assert and (command != "run" or inputs.demo):
        raise ActionError("Input 'assert' requires command 'run' without demo='true'")
    for name, path in (("baseline", inputs.baseline), ("upstream-conformance", inputs.upstream_conformance)):
        if not path:
            continue
        if command != "run" or inputs.demo:
            raise ActionError(f"Input '{name}' requires command 'run' without demo='true'")
        if re.search(r"[\x00-\x1f\x7f-\x9f\u2028\u2029]", path):
            raise ActionError(f"Input '{name}' cannot contain control characters or newlines")

    if command == "setup":
        disallowed = [
            name
            for name, present in (
                ("url", bool(inputs.url)),
                ("config", bool(inputs.config)),
                ("endpoint", bool(inputs.endpoint)),
                ("protocol", bool(inputs.protocol)),
                ("all-protocols", inputs.all_protocols),
                ("demo", inputs.demo),
                ("duration", bool(inputs.duration)),
                ("report", bool(inputs.report)),
                ("format", bool(inputs.report_format)),
            )
            if present
        ]
        if disallowed:
            raise ActionError(
                f"command 'setup' only installs starling onto PATH; remove {', '.join(disallowed)} "
                "or set command to 'check' or 'run'"
            )
        return None

    if report_path is None:
        raise ActionError(f"Internal error: report path is required for command {command!r}")

    if command == "check":
        if inputs.duration:
            raise ActionError("Input 'duration' is only supported for command 'run'")
        if inputs.report_format:
            raise ActionError("Input 'format' is only supported for command 'run'")
        targets = [
            name
            for name, active in (
                ("demo", inputs.demo),
                ("url", bool(inputs.url)),
                ("config", bool(inputs.config)),
            )
            if active
        ]
        if len(targets) > 1:
            raise ActionError(
                f"For command 'check', choose at most one of demo, url, or config "
                f"(got {', '.join(targets)})"
            )
        if inputs.endpoint and not inputs.config:
            raise ActionError("Input 'endpoint' requires 'config' for command 'check'")
        if inputs.all_protocols and inputs.protocol:
            raise ActionError("Choose either 'protocol' or 'all-protocols', not both")

        argv = [str(binary_path), "check"]
        if inputs.demo:
            argv.append("--demo")
        elif inputs.url:
            argv.extend(["--url", inputs.url])
        elif inputs.config:
            argv.extend(["--config", inputs.config])
        if inputs.endpoint:
            argv.extend(["--endpoint", inputs.endpoint])
        if inputs.all_protocols:
            argv.append("--all-protocols")
        elif inputs.protocol:
            argv.extend(["--protocol", inputs.protocol])
        argv.extend(["--report", str(report_path)])
        return argv

    # command == "run"
    if inputs.url:
        raise ActionError("Input 'url' is only supported for command 'check'")
    if inputs.all_protocols:
        raise ActionError("Input 'all-protocols' is only supported for command 'check'")
    if inputs.demo and inputs.config:
        raise ActionError("For command 'run', choose either 'demo' or 'config', not both")
    if inputs.demo and inputs.endpoint:
        raise ActionError("Input 'endpoint' cannot be used with demo='true' for command 'run'")
    if "," in inputs.protocol:
        raise ActionError(
            "Comma-separated 'protocol' lists are only supported for command 'check'; "
            "pass a single protocol revision for command 'run'"
        )

    argv = [str(binary_path), "demo" if inputs.demo else "run", "--headless"]
    if inputs.require_assert:
        argv.append("--assert")
    if inputs.baseline:
        argv.extend(["--baseline", inputs.baseline])
    if inputs.upstream_conformance:
        argv.extend(["--upstream-conformance", inputs.upstream_conformance])
    if not inputs.demo and inputs.config:
        argv.extend(["--config", inputs.config])
    if inputs.endpoint:
        argv.extend(["--endpoint", inputs.endpoint])
    if inputs.protocol:
        argv.extend(["--protocol", inputs.protocol])
    if inputs.duration:
        argv.extend(["--duration", inputs.duration])
    if inputs.report_format:
        argv.extend(["--format", inputs.report_format])
    argv.extend(["--report", str(report_path)])
    return argv


def _md_cell(value: Any) -> str:
    text = "-" if value is None else str(value)
    return text.replace("|", "\\|").replace("\r", " ").replace("\n", " ").strip() or "-"


def _fmt_ms(value: Any) -> str:
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        return f"{value:.2f} ms"
    return "-"


def format_conformance_summary(data: dict[str, Any], *, exit_code: int = 0) -> str:
    """Format a privacy-safe Markdown summary from conformance.json (ADR-0004)."""
    verdict = _md_cell(data.get("verdict", "unknown"))
    suite = _md_cell(data.get("suite", "unknown"))
    profiles = data.get("profiles") if isinstance(data.get("profiles"), list) else []

    lines = [
        "### Starling Conformance Check",
        "",
        f"- **Verdict:** `{verdict}` (exit `{exit_code}`)",
        f"- **Suite:** `{suite}`",
        f"- **Profiles checked:** {len(profiles)}",
        "",
    ]
    if profiles:
        lines.extend([
            "| Requested | Negotiated | Verdict | Checks Passed | Non-Passing Rules |",
            "| --- | --- | --- | --- | --- |",
        ])
        for profile in profiles:
            if not isinstance(profile, dict):
                continue
            requested = _md_cell(profile.get("requested"))
            negotiated = _md_cell(profile.get("negotiated"))
            p_verdict = _md_cell(profile.get("verdict"))
            checks = profile.get("checks") if isinstance(profile.get("checks"), list) else []
            passed = sum(
                1 for item in checks if isinstance(item, dict) and item.get("status") == "pass"
            )
            issues = [
                f"`{_md_cell(item.get('rule'))}`: {_md_cell(item.get('status'))} "
                f"({_md_cell(item.get('evidence'))})"
                for item in checks
                if isinstance(item, dict) and item.get("status") != "pass"
            ]
            issue_text = "; ".join(issues) if issues else "-"
            lines.append(
                f"| `{requested}` | `{negotiated}` | `{p_verdict}` | "
                f"{passed}/{len(checks)} | {issue_text} |"
            )
        lines.append("")
    return "\n".join(lines)


def _comparison_value(value: Any, unit: str) -> str:
    if type(value) is int and value.bit_length() <= 64:
        return f"{value}{unit}"
    if type(value) is float and math.isfinite(value):
        return f"{value:.6g}{unit}"
    return "-"


def _comparison_lines(comparison: dict[str, Any]) -> list[str]:
    lines = ["#### Baseline Comparison", ""]
    regression = comparison.get("regression")
    verdicts = {}
    if isinstance(regression, dict):
        status = regression.get("status")
        statuses = {"passed": "PASS", "failed": "FAIL", "incomplete": "INCOMPLETE"}
        verdict = statuses.get(status, "unknown") if isinstance(status, str) else "unknown"
        lines.extend([f"**Regression gate:** `{verdict}`", ""])
        checks = regression.get("checks")
        if isinstance(checks, list):
            for check in checks:
                if isinstance(check, dict) and isinstance(check.get("metric"), str):
                    passed = check.get("passed")
                    verdicts[check["metric"]] = (
                        "PASS" if passed is True else "FAIL" if passed is False else "INCOMPLETE"
                    )

    lines.extend(["| Metric | Baseline | Current | Delta | Change | Check |",
                  "| --- | ---: | ---: | ---: | ---: | --- |"])
    for field, label, unit, rule in COMPARISON_METRICS:
        metric = comparison.get(field)
        if not isinstance(metric, dict):
            continue
        baseline = _comparison_value(metric.get("baseline"), unit)
        current = _comparison_value(metric.get("current"), unit)
        delta = _comparison_value(metric.get("delta"), " pp" if unit == "%" else unit)
        change = _comparison_value(metric.get("change_pct"), "%") if unit in (" ms", " req/s") else "-"
        result = f"`{verdicts[rule]}`" if rule in verdicts else "-"
        lines.append(f"| `{label}` | {baseline} | {current} | {delta} | {change} | {result} |")
    lines.append("")
    return lines


def _upstream_identifier(value: Any) -> bool:
    return (isinstance(value, str) and len(value) <= 80
            and not value.lower().startswith("www.")
            and re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*(?:/[A-Za-z0-9][A-Za-z0-9._-]*)*", value) is not None)


def _upstream_lines(block: dict[str, Any]) -> list[str]:
    verdict = block.get("verdict")
    scenarios = block.get("scenarios")
    counters = ("scenarios_passed", "scenarios_total", "scenarios_failed", "checks_total",
                "passed", "failed", "warnings", "skipped", "info", "wire_schema_failures")
    if (block.get("source") != "modelcontextprotocol/conformance" or verdict not in ("pass", "fail")
            or not isinstance(scenarios, list)
            or any(type(block.get(k)) is not int or not 0 <= block[k] < 2**64 for k in counters)):
        return []

    lines = [
        "#### Upstream MCP Conformance", "",
        f"**Verdict:** `{verdict.upper()}`", "",
        f"**Scenarios:** {block['scenarios_passed']}/{block['scenarios_total']} passed, "
        f"{block['scenarios_failed']} failed", "",
        "| Checks passed | Failed | Warnings | Skipped | Wire schema failures |",
        "| ---: | ---: | ---: | ---: | ---: |",
        f"| {block['passed']} | {block['failed']} | {block['warnings']} | {block['skipped']} | "
        f"{block['wire_schema_failures']} |", "",
    ]
    if block["failed"]:
        shown = 0
        for scenario in scenarios:
            if not isinstance(scenario, dict) or scenario.get("verdict") != "fail":
                continue
            name, ids = scenario.get("name"), scenario.get("failed_check_ids")
            if not _upstream_identifier(name) or not isinstance(ids, list):
                continue
            safe_ids = [f"`{item}`" for item in ids[:5] if _upstream_identifier(item)]
            lines.append(f"- `{name}`" + (": " + ", ".join(safe_ids) if safe_ids else ""))
            shown += 1
            if shown == 5:
                break
        lines.append("")
    return lines


def format_run_summary(data: dict[str, Any], *, exit_code: int = 0) -> str:
    """Format a privacy-safe Markdown summary from summary.json (ADR-0004)."""
    status = data.get("status")
    if status not in ("ready", "running", "stopping", "completed", "stopped", "failed"):
        status = "unknown"
    elapsed_ms = data.get("elapsed_ms")
    calls = data.get("calls") if isinstance(data.get("calls"), dict) else {}
    total_calls = calls.get("count") if isinstance(calls.get("count"), int) else 0
    failed_calls = calls.get("failed") if isinstance(calls.get("failed"), int) else 0
    error_rate = f"{(failed_calls / total_calls) * 100.0:.2f}%" if total_calls > 0 else "-"
    protocols = data.get("protocols") if isinstance(data.get("protocols"), list) else []
    safe_protocols = [
        f"`{item}`" for item in protocols
        if isinstance(item, str) and re.fullmatch(r"[0-9]{4}-[0-9]{2}-[0-9]{2}", item)
    ]

    lines = [
        "### Starling Workload Run",
        "",
        f"- **Status:** `{status}` (exit `{exit_code}`)",
    ]
    if isinstance(elapsed_ms, (int, float)) and not isinstance(elapsed_ms, bool):
        lines.append(f"- **Elapsed:** {elapsed_ms / 1000.0:.2f} s")
    if safe_protocols:
        lines.append(f"- **Negotiated protocols:** {', '.join(safe_protocols)}")

    acceptance = data.get("acceptance") if isinstance(data.get("acceptance"), dict) else None
    assertions = data.get("assertions") if isinstance(data.get("assertions"), list) else []
    if assertions:
        a_passed = sum(
            1 for item in assertions if isinstance(item, dict) and item.get("status") == "passed"
        )
        a_failed = sum(
            1 for item in assertions if isinstance(item, dict) and item.get("status") == "failed"
        )
        lines.append(f"- **Case assertions:** {a_passed} passed, {a_failed} failed ({len(assertions)} total)")

    lines.extend([
        "",
        "| Calls | Failed | Error Rate | p50 | p95 | p99 |",
        "| ---: | ---: | ---: | ---: | ---: | ---: |",
        f"| {total_calls} | {failed_calls} | {error_rate} | "
        f"{_fmt_ms(calls.get('p50_ms'))} | {_fmt_ms(calls.get('p95_ms'))} | "
        f"{_fmt_ms(calls.get('p99_ms'))} |",
        "",
    ])

    if acceptance is not None:
        gate_status = acceptance.get("status")
        if gate_status not in ("passed", "failed", "incomplete"):
            gate_status = "unknown"
        checks = acceptance.get("checks") if isinstance(acceptance.get("checks"), list) else []
        lines.extend([
            "#### Performance Contract", "", f"**Status:** `{gate_status}`", "",
            "| Metric | Expected | Observed | Result |",
            "| --- | --- | ---: | --- |",
        ])
        for check in checks:
            if not isinstance(check, dict):
                continue
            metric = check.get("metric")
            if not isinstance(metric, str) or metric not in CONTRACT_UNITS:
                metric = "unknown"
            expected = check.get("expected")
            if not isinstance(expected, str) or not CONTRACT_LIMIT_RE.fullmatch(expected):
                expected = "-"
            observed = check.get("observed")
            obs_text = "no samples" if observed is None else "-"
            if type(observed) in (int, float) and metric in CONTRACT_UNITS:
                if check.get("unit") == CONTRACT_UNITS[metric]:
                    obs_text = f"{observed} {CONTRACT_UNITS[metric]}"
            passed = check.get("passed")
            result = "PASS" if passed is True else "FAIL" if passed is False else "INCOMPLETE"
            lines.append(f"| `{metric}` | `{expected}` | {obs_text} | `{result}` |")
        lines.append("")

    comparison = data.get("comparison")
    if isinstance(comparison, dict):
        lines.extend(_comparison_lines(comparison))

    upstream = data.get("upstream_conformance")
    if isinstance(upstream, dict):
        lines.extend(_upstream_lines(upstream))

    return "\n".join(lines)


def render_step_summary(command: str, report_dir: Path | None, *, exit_code: int) -> str | None:
    if command == "setup" or report_dir is None:
        return None
    if command == "check":
        report_file = report_dir / "conformance.json"
        if report_file.is_file():
            data = json.loads(report_file.read_text(encoding="utf-8"))
            if isinstance(data, dict):
                return format_conformance_summary(data, exit_code=exit_code)
        return (
            f"### Starling Conformance Check\n\n"
            f"- **Exit code:** `{exit_code}`\n"
            "- No `conformance.json` report was written.\n"
        )
    if command == "run":
        report_file = report_dir / "summary.json"
        if report_file.is_file():
            data = json.loads(report_file.read_text(encoding="utf-8"))
            if isinstance(data, dict):
                return format_run_summary(data, exit_code=exit_code)
        return (
            f"### Starling Workload Run\n\n"
            f"- **Exit code:** `{exit_code}`\n"
            "- No `summary.json` report was written (enable `json` format for metrics summary).\n"
        )
    return None


def append_github_path(bin_dir: Path, github_path_file: str | Path | None) -> None:
    if not github_path_file:
        return
    with Path(github_path_file).open("a", encoding="utf-8", newline="\n") as handle:
        handle.write(f"{bin_dir}\n")


def write_github_outputs(outputs: dict[str, str], github_output_file: str | Path | None) -> None:
    if not github_output_file:
        return
    with Path(github_output_file).open("a", encoding="utf-8", newline="\n") as handle:
        for key, value in outputs.items():
            if "\n" in value or "\r" in value:
                delimiter = f"STARLING_EOF_{secrets.token_hex(8)}"
                handle.write(f"{key}<<{delimiter}\n{value}\n{delimiter}\n")
            else:
                handle.write(f"{key}={value}\n")


def append_step_summary(markdown: str | None, summary_file: str | Path | None) -> None:
    if not markdown or not summary_file:
        return
    with Path(summary_file).open("a", encoding="utf-8", newline="\n") as handle:
        handle.write(markdown)
        if not markdown.endswith("\n"):
            handle.write("\n")


def install_starling(
    version: str,
    target: str,
    dest_dir: Path,
    *,
    repo: str = DEFAULT_REPO,
    token: str = "",
    downloader: Callable[..., Path] = download_file,
) -> Path:
    validate_repo(repo)
    version = normalize_version(version)
    archive_name = f"starling-{version}-{target}.tar.gz"
    base_url = f"https://github.com/{repo}/releases/download/v{version}"

    with tempfile.TemporaryDirectory(prefix="starling-download-") as tmp:
        tmp_dir = Path(tmp)
        sums_path = downloader(f"{base_url}/SHA256SUMS.txt", tmp_dir / "SHA256SUMS.txt", token=token)
        expected_sha = lookup_checksum(sums_path.read_text(encoding="utf-8"), archive_name)
        tarball_path = downloader(f"{base_url}/{archive_name}", tmp_dir / archive_name, token=token)
        verify_sha256(tarball_path, expected_sha)
        return safe_extract_binary(tarball_path, dest_dir, binary_name="starling")


def run_action(
    env: dict[str, str] | None = None,
    *,
    repo: str = DEFAULT_REPO,
    fetch_latest: Callable[[str, str], dict[str, Any]] | None = None,
    downloader: Callable[..., Path] = download_file,
    runner: Callable[..., subprocess.CompletedProcess[Any]] = subprocess.run,
) -> int:
    source_env = dict(os.environ if env is None else env)
    inputs = load_inputs(source_env)

    # Validate command and arguments early before downloading anything.
    temp_root = Path(source_env.get("RUNNER_TEMP") or tempfile.gettempdir())
    bin_dir = temp_root / "starling-bin"
    planned_binary = bin_dir / "starling"
    report_path = resolve_report_path(inputs.command, inputs.report, runner_temp=temp_root)
    validate_and_build_argv(planned_binary, inputs, report_path)

    target = resolve_target(
        runner_os=source_env.get("RUNNER_OS"),
        runner_arch=source_env.get("RUNNER_ARCH"),
    )
    version = resolve_version(
        inputs.version,
        repo=repo,
        token=inputs.github_token,
        fetch_latest=fetch_latest,
    )

    binary_path = install_starling(
        version,
        target,
        bin_dir,
        repo=repo,
        token=inputs.github_token,
        downloader=downloader,
    )
    verified = verify_installed_binary(binary_path, version, env=source_env, runner=runner)
    print(f"Installed {verified} ({target}) at {binary_path}", flush=True)

    append_github_path(bin_dir, source_env.get("GITHUB_PATH"))

    argv = validate_and_build_argv(binary_path, inputs, report_path)
    write_github_outputs(
        {
            "version": version,
            "binary-path": str(binary_path),
            "report-path": "" if report_path is None else str(report_path),
        },
        source_env.get("GITHUB_OUTPUT"),
    )

    if argv is None:
        return 0

    proc = runner(argv, shell=False, check=False, env=sanitized_child_env(source_env))
    if inputs.summary:
        summary_md = render_step_summary(inputs.command, report_path, exit_code=proc.returncode)
        append_step_summary(summary_md, source_env.get("GITHUB_STEP_SUMMARY"))
    return int(proc.returncode)


def main() -> int:
    try:
        return run_action()
    except ActionError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
