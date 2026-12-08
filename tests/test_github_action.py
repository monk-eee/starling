import hashlib
import io
import json
from pathlib import Path
import subprocess
import sys
import tarfile
from tempfile import TemporaryDirectory
import unittest
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / ".github" / "action"))

import starling_action as action  # noqa: E402


def make_tarball(path: Path, entries: list[tuple[str, bytes | None, int | None, str | None]]) -> Path:
    """Build a .tar.gz archive with custom member types for extraction tests."""
    with tarfile.open(path, "w:gz") as tar:
        for name, data, member_type, linkname in entries:
            info = tarfile.TarInfo(name=name)
            if member_type is not None:
                info.type = member_type
            if linkname is not None:
                info.linkname = linkname
            if data is not None:
                info.size = len(data)
                tar.addfile(info, io.BytesIO(data))
            else:
                info.size = 0
                tar.addfile(info)
    return path


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


class TargetResolutionTests(unittest.TestCase):
    def test_resolves_all_four_release_targets(self):
        cases = [
            ("Linux", "X64", "x86_64-unknown-linux-gnu"),
            ("Linux", "ARM64", "aarch64-unknown-linux-gnu"),
            ("macOS", "X64", "x86_64-apple-darwin"),
            ("macOS", "ARM64", "aarch64-apple-darwin"),
            ("Darwin", "arm64", "aarch64-apple-darwin"),
            ("Darwin", "x86_64", "x86_64-apple-darwin"),
            ("linux", "aarch64", "aarch64-unknown-linux-gnu"),
            ("linux", "amd64", "x86_64-unknown-linux-gnu"),
        ]
        for runner_os, runner_arch, expected in cases:
            with self.subTest(runner_os=runner_os, runner_arch=runner_arch):
                self.assertEqual(action.resolve_target(runner_os, runner_arch), expected)

    def test_rejects_windows_and_unknown_arch(self):
        with self.assertRaisesRegex(action.ActionError, "cargo install --locked starling-flock"):
            action.resolve_target("Windows", "X64")
        with self.assertRaisesRegex(action.ActionError, "Unsupported runner platform"):
            action.resolve_target("Linux", "riscv64")


class VersionAndRedirectTests(unittest.TestCase):
    def test_default_version_matches_release(self):
        self.assertEqual(action.DEFAULT_VERSION, "0.7.0")
        self.assertEqual(action.load_inputs({}).version, "0.7.0")

    def test_normalizes_valid_versions_and_rejects_invalid(self):
        self.assertEqual(action.normalize_version("0.7.0"), "0.7.0")
        self.assertEqual(action.normalize_version("v0.7.0"), "0.7.0")
        self.assertEqual(action.normalize_version("0.6.0"), "0.6.0")
        self.assertEqual(action.normalize_version("v0.6.0"), "0.6.0")
        self.assertEqual(action.normalize_version("0.5.1"), "0.5.1")
        self.assertEqual(action.normalize_version("v0.5.1"), "0.5.1")
        self.assertEqual(action.normalize_version("  v1.23.4  "), "1.23.4")

        for bad in ("", "   ", "0.5", "v0.5.1-rc.1", "vv0.5.1", "../0.5.1", "0.5.1;id"):
            with self.subTest(bad=bad):
                with self.assertRaises(action.ActionError):
                    action.normalize_version(bad)

    def test_resolves_latest_via_api_callback(self):
        seen = []

        def fake_fetch(repo, token):
            seen.append((repo, token))
            return {"tag_name": "v0.6.0"}

        resolved = action.resolve_version(
            "latest",
            repo="monk-eee/starling",
            token="tok-123",
            fetch_latest=fake_fetch,
        )
        self.assertEqual(resolved, "0.6.0")
        self.assertEqual(seen, [("monk-eee/starling", "tok-123")])

        with self.assertRaisesRegex(action.ActionError, "tag_name"):
            action.resolve_version("latest", fetch_latest=lambda _r, _t: {})

    def test_redirect_handler_strips_auth_cross_host_and_blocks_http(self):
        handler = action._SafeRedirectHandler()
        orig = urllib.request.Request(
            "https://github.com/monk-eee/starling/releases/download/v0.5.1/SHA256SUMS.txt",
            headers={"Authorization": "Bearer secret-token", "User-Agent": "test"},
        )
        redirected = handler.redirect_request(
            orig,
            None,
            302,
            "Found",
            {},
            "https://objects.githubusercontent.com/signed-asset?sig=abc",
        )
        self.assertIsNotNone(redirected)
        self.assertNotIn("Authorization", redirected.headers)
        self.assertNotIn("Authorization", redirected.unredirected_hdrs)

        with self.assertRaisesRegex(action.ActionError, "non-HTTPS"):
            handler.redirect_request(orig, None, 302, "Found", {}, "http://example.com/downgrade")


class ChecksumVerificationTests(unittest.TestCase):
    def test_parses_checksums_and_verifies_matching_and_mismatched_files(self):
        with TemporaryDirectory(prefix="starling-sha-test-") as tmp:
            root = Path(tmp)
            tarball = root / "starling-0.5.1-x86_64-unknown-linux-gnu.tar.gz"
            payload = b"synthetic-tarball-content"
            tarball.write_bytes(payload)
            digest = sha256_bytes(payload)

            sums_text = (
                f"{'a' * 64}  starling-0.5.1-aarch64-apple-darwin.tar.gz\n"
                f"{digest.upper()} *./{tarball.name}\n"
            )
            expected = action.lookup_checksum(sums_text, tarball.name)
            self.assertEqual(expected, digest)
            self.assertEqual(action.verify_sha256(tarball, expected), digest)

            with self.assertRaisesRegex(action.ActionError, "checksum mismatch"):
                action.verify_sha256(tarball, "0" * 64)

            with self.assertRaisesRegex(action.ActionError, "does not contain"):
                action.lookup_checksum(sums_text, "starling-0.5.1-missing.tar.gz")

    def test_rejects_malformed_and_duplicate_checksum_lines(self):
        with self.assertRaisesRegex(action.ActionError, "Malformed"):
            action.parse_sha256sums("not-a-sha  starling-0.5.1-x86_64-unknown-linux-gnu.tar.gz\n")
        dup = (
            f"{'a' * 64}  starling-0.5.1-x86_64-unknown-linux-gnu.tar.gz\n"
            f"{'b' * 64}  starling-0.5.1-x86_64-unknown-linux-gnu.tar.gz\n"
        )
        with self.assertRaisesRegex(action.ActionError, "Duplicate"):
            action.parse_sha256sums(dup)


class SafeTarExtractionTests(unittest.TestCase):
    def test_extracts_only_regular_starling_binary_and_allows_reinstall(self):
        with TemporaryDirectory(prefix="starling-tar-ok-") as tmp:
            root = Path(tmp)
            archive = make_tarball(
                root / "release.tar.gz",
                [
                    ("starling", b"#!/bin/sh\necho starling 0.5.1\n", tarfile.REGTYPE, None),
                    ("LICENSE", b"MIT", tarfile.REGTYPE, None),
                    ("README.md", b"# Starling", tarfile.REGTYPE, None),
                ],
            )
            dest = root / "bin"
            installed = action.safe_extract_binary(archive, dest)
            self.assertEqual(installed, dest / "starling")
            self.assertEqual(installed.read_bytes(), b"#!/bin/sh\necho starling 0.5.1\n")
            self.assertEqual(sorted(p.name for p in dest.iterdir()), ["starling"])

            # Re-install with ./starling path overwrites atomically.
            archive_dot = make_tarball(
                root / "release-dot.tar.gz",
                [("./starling", b"updated-binary", tarfile.REGTYPE, None)],
            )
            installed_again = action.safe_extract_binary(archive_dot, dest)
            self.assertEqual(installed_again.read_bytes(), b"updated-binary")

    def test_rejects_traversal_absolute_paths_symlinks_and_missing_binary(self):
        with TemporaryDirectory(prefix="starling-tar-bad-") as tmp:
            root = Path(tmp)
            dest = root / "bin"
            bad_cases = [
                (
                    "traversal",
                    [("../evil", b"x", tarfile.REGTYPE, None), ("starling", b"ok", tarfile.REGTYPE, None)],
                    "path traversal",
                ),
                (
                    "absolute",
                    [("/etc/passwd", b"x", tarfile.REGTYPE, None), ("starling", b"ok", tarfile.REGTYPE, None)],
                    "absolute path",
                ),
                (
                    "symlink",
                    [("starling", None, tarfile.SYMTYPE, "/bin/sh")],
                    "link entry",
                ),
                (
                    "hardlink",
                    [("starling", b"ok", tarfile.REGTYPE, None), ("alias", None, tarfile.LNKTYPE, "starling")],
                    "link entry",
                ),
                (
                    "missing",
                    [("LICENSE", b"MIT", tarfile.REGTYPE, None)],
                    "did not contain",
                ),
                (
                    "nested-only",
                    [("nested/starling", b"ok", tarfile.REGTYPE, None)],
                    "did not contain",
                ),
                (
                    "empty",
                    [("starling", b"", tarfile.REGTYPE, None)],
                    "is empty",
                ),
            ]
            for label, entries, pattern in bad_cases:
                with self.subTest(label=label):
                    archive = make_tarball(root / f"{label}.tar.gz", entries)
                    with self.assertRaisesRegex(action.ActionError, pattern):
                        action.safe_extract_binary(archive, dest)


class CommandAndArgvTests(unittest.TestCase):
    def setUp(self):
        self.bin_path = Path("/tmp/starling-bin/starling")
        self.report_dir = Path("/tmp/starling-report/out")

    def test_setup_command_and_invalid_command(self):
        self.assertIsNone(
            action.validate_and_build_argv(self.bin_path, action.ActionInputs(command="setup"), None)
        )
        with self.assertRaisesRegex(action.ActionError, "Unsupported command"):
            action.validate_and_build_argv(self.bin_path, action.ActionInputs(command="delete"), None)
        with self.assertRaisesRegex(action.ActionError, "only installs starling"):
            action.validate_and_build_argv(
                self.bin_path,
                action.ActionInputs(command="setup", url="http://127.0.0.1:8081/mcp"),
                None,
            )

    def test_check_argv_and_validation(self):
        argv_demo = action.validate_and_build_argv(
            self.bin_path,
            action.ActionInputs(command="check", demo=True, all_protocols=True),
            self.report_dir,
        )
        self.assertEqual(
            argv_demo,
            [str(self.bin_path), "check", "--demo", "--all-protocols", "--report", str(self.report_dir)],
        )

        argv_url = action.validate_and_build_argv(
            self.bin_path,
            action.ActionInputs(
                command="check",
                url="https://mcp.example.test/mcp",
                protocol="2025-11-25,2025-06-18",
            ),
            self.report_dir,
        )
        self.assertEqual(
            argv_url,
            [
                str(self.bin_path),
                "check",
                "--url",
                "https://mcp.example.test/mcp",
                "--protocol",
                "2025-11-25,2025-06-18",
                "--report",
                str(self.report_dir),
            ],
        )

        argv_cfg = action.validate_and_build_argv(
            self.bin_path,
            action.ActionInputs(command="check", config="starling.yaml", endpoint="staging"),
            self.report_dir,
        )
        self.assertEqual(
            argv_cfg,
            [
                str(self.bin_path),
                "check",
                "--config",
                "starling.yaml",
                "--endpoint",
                "staging",
                "--report",
                str(self.report_dir),
            ],
        )

        invalid_checks = [
            action.ActionInputs(command="check", demo=True, url="http://127.0.0.1:8081/mcp"),
            action.ActionInputs(command="check", demo=True, config="starling.yaml"),
            action.ActionInputs(command="check", url="http://127.0.0.1:8081/mcp", config="starling.yaml"),
            action.ActionInputs(command="check", endpoint="staging"),
            action.ActionInputs(command="check", demo=True, protocol="2025-11-25", all_protocols=True),
            action.ActionInputs(command="check", demo=True, duration="5s"),
            action.ActionInputs(command="check", demo=True, report_format="html"),
        ]
        for cfg in invalid_checks:
            with self.subTest(cfg=cfg):
                with self.assertRaises(action.ActionError):
                    action.validate_and_build_argv(self.bin_path, cfg, self.report_dir)

    def test_run_argv_and_validation(self):
        argv_demo = action.validate_and_build_argv(
            self.bin_path,
            action.ActionInputs(command="run", demo=True, duration="1s", report_format="html,json"),
            self.report_dir,
        )
        self.assertEqual(
            argv_demo,
            [
                str(self.bin_path),
                "demo",
                "--headless",
                "--duration",
                "1s",
                "--format",
                "html,json",
                "--report",
                str(self.report_dir),
            ],
        )

        argv_run = action.validate_and_build_argv(
            self.bin_path,
            action.ActionInputs(
                command="run",
                config="examples/performance-gate.yaml",
                endpoint="canary",
                protocol="2025-11-25",
                duration="10s",
                report_format="html,junit",
            ),
            self.report_dir,
        )
        self.assertEqual(
            argv_run,
            [
                str(self.bin_path),
                "run",
                "--headless",
                "--config",
                "examples/performance-gate.yaml",
                "--endpoint",
                "canary",
                "--protocol",
                "2025-11-25",
                "--duration",
                "10s",
                "--format",
                "html,junit",
                "--report",
                str(self.report_dir),
            ],
        )

        invalid_runs = [
            action.ActionInputs(command="run", url="http://127.0.0.1:8081/mcp"),
            action.ActionInputs(command="run", all_protocols=True),
            action.ActionInputs(command="run", demo=True, config="starling.yaml"),
            action.ActionInputs(command="run", demo=True, endpoint="staging"),
            action.ActionInputs(command="run", demo=True, protocol="2025-11-25,2025-06-18"),
        ]
        for cfg in invalid_runs:
            with self.subTest(cfg=cfg):
                with self.assertRaises(action.ActionError):
                    action.validate_and_build_argv(self.bin_path, cfg, self.report_dir)

    def test_assert_input_only_forwards_flag_for_workload_runs(self):
        env = {"INPUT_COMMAND": "run", "INPUT_CONFIG": "starling.yaml", "INPUT_ASSERT": "true"}
        argv = action.validate_and_build_argv(self.bin_path, action.load_inputs(env), self.report_dir)
        self.assertEqual(argv, [str(self.bin_path), "run", "--headless", "--assert",
                                "--config", "starling.yaml", "--report", str(self.report_dir)])
        for command, demo in [("setup", "false"), ("check", "false"), ("run", "true")]:
            with self.subTest(command=command, demo=demo):
                inputs = action.load_inputs({"INPUT_COMMAND": command, "INPUT_DEMO": demo, "INPUT_ASSERT": "true"})
                with self.assertRaisesRegex(action.ActionError, "'assert' requires command 'run' without demo"):
                    action.validate_and_build_argv(self.bin_path, inputs, self.report_dir)
        with self.assertRaisesRegex(action.ActionError, "Invalid boolean value for 'assert'"):
            action.load_inputs({"INPUT_ASSERT": "yes"})

    def test_baseline_forwarded_as_one_argument_with_or_without_assert(self):
        baseline = "saved reports/summary.json"
        for flag, extra in [("false", []), ("true", ["--assert"])]:
            with self.subTest(flag=flag):
                inputs = action.load_inputs({"INPUT_COMMAND": "run", "INPUT_BASELINE": baseline,
                                             "INPUT_ASSERT": flag})
                self.assertEqual(action.validate_and_build_argv(self.bin_path, inputs, self.report_dir),
                                 [str(self.bin_path), "run", "--headless", *extra, "--baseline",
                                  baseline, "--report", str(self.report_dir)])

    def test_baseline_rejected_outside_workload_runs(self):
        for command, demo in [("setup", False), ("check", False), ("run", True)]:
            with self.subTest(command=command, demo=demo):
                inputs = action.ActionInputs(command=command, demo=demo, baseline="saved")
                with self.assertRaisesRegex(action.ActionError, "'baseline' requires command 'run'"):
                    action.validate_and_build_argv(self.bin_path, inputs, self.report_dir)

    def test_upstream_forwarding_alone_and_with_regression_gate(self):
        for path, env, flags in [
            ("official results", {}, []),
            ("server/checks.json", {"INPUT_ASSERT": "true", "INPUT_BASELINE": "base"},
             ["--assert", "--baseline", "base"]),
        ]:
            with self.subTest(path=path):
                inputs = action.load_inputs({"INPUT_COMMAND": "run", "INPUT_UPSTREAM_CONFORMANCE": path, **env})
                self.assertEqual(action.validate_and_build_argv(self.bin_path, inputs, self.report_dir),
                                 [str(self.bin_path), "run", "--headless", *flags, "--upstream-conformance",
                                  path, "--report", str(self.report_dir)])

    def test_upstream_rejected_outside_workload_runs(self):
        for command, demo in [("setup", "false"), ("check", "false"), ("run", "true")]:
            with self.subTest(command=command, demo=demo):
                inputs = action.load_inputs({"INPUT_COMMAND": command, "INPUT_DEMO": demo,
                                             "INPUT_UPSTREAM_CONFORMANCE": "official results"})
                with self.assertRaisesRegex(action.ActionError, "'upstream-conformance' requires command 'run'"):
                    action.validate_and_build_argv(self.bin_path, inputs, self.report_dir)

    def test_report_inputs_reject_controls_before_any_trimming(self):
        for key in ["INPUT_BASELINE", "INPUT_UPSTREAM_CONFORMANCE"]:
            for path in ["\nsaved", "saved\r", "a\tb", "saved\x00", "saved\x7f", "a\u0085b", "\u2028"]:
                with self.subTest(key=key, path=path):
                    inputs = action.load_inputs({"INPUT_COMMAND": "run", key: path})
                    with self.assertRaisesRegex(action.ActionError, "control characters"):
                        action.validate_and_build_argv(self.bin_path, inputs, self.report_dir)

    def test_parse_bool_rejects_non_boolean(self):
        self.assertTrue(action.parse_bool("true", "demo"))
        self.assertFalse(action.parse_bool("FALSE", "demo"))
        self.assertTrue(action.parse_bool("", "summary", default=True))
        with self.assertRaisesRegex(action.ActionError, "Invalid boolean"):
            action.parse_bool("yes", "demo")


class JobSummaryFormattingTests(unittest.TestCase):
    def test_official_verdict_and_bounded_public_identifiers_in_job_summary(self):
        with TemporaryDirectory() as tmp:
            report = Path(tmp)
            for failed in [0, 1]:
                verdict = "fail" if failed else "pass"
                row = dict(name="server-init", verdict=verdict, passed=1-failed, failed=failed,
                           warnings=1, skipped=2, info=0, failed_check_ids=[])
                scenarios = [dict(row, name=f"server-{i}") for i in range(6)]
                if failed:
                    for scenario in scenarios:
                        scenario["failed_check_ids"] = [
                            "wire/schema.v1", "https://private.test", '{"args":"PRIVATE"}',
                            "//private.test/path", "X" * 81, "truncated-id",
                        ]
                    scenarios.insert(0, dict(row, name="/private/path"))
                n = len(scenarios)
                block = dict(source="modelcontextprotocol/conformance", verdict=verdict, scenarios=scenarios,
                             scenarios_total=n, scenarios_passed=n*(1-failed), scenarios_failed=n*failed,
                             checks_total=4*n, passed=n*(1-failed), failed=n*failed, warnings=n,
                             skipped=2*n, info=0, wire_schema_failures=failed, payload="PRIVATE")
                (report / "summary.json").write_text(json.dumps({"upstream_conformance": block}), encoding="utf-8")
                summary = report / f"{verdict}.md"
                action.append_step_summary(action.render_step_summary("run", report, exit_code=failed), summary)
                md = summary.read_text(encoding="utf-8")
                self.assertIn(f"#### Upstream MCP Conformance\n\n**Verdict:** `{verdict.upper()}`", md)
                self.assertIn(f"{n*(1-failed)}/{n} passed, {n*failed} failed", md)
                self.assertIn(f"| {n*(1-failed)} | {n*failed} | {n} | {2*n} | {failed} |", md)
                if failed:
                    self.assertIn("`server-4`: `wire/schema.v1`", md)
                else:
                    self.assertNotIn("`server-0`", md)
                for forbidden in ["server-5", "private", "PRIVATE", "X"*80, "truncated-id"]:
                    self.assertNotIn(forbidden, md)

                for invalid in [dict(source="unofficial"), dict(verdict="PRIVATE"),
                                dict(passed=True), dict(wire_schema_failures="PRIVATE")]:
                    malformed = action.format_run_summary({"upstream_conformance": {**block, **invalid}})
                    self.assertNotIn("Upstream MCP Conformance", malformed)
                    self.assertNotIn("PRIVATE", malformed)

    def test_conformance_summary_formats_verdicts_without_leaking_extra_fields(self):
        sample = {
            "schema_version": 1,
            "suite": "mcp.streamable-http.core.v1",
            "verdict": "fail",
            "secret_debug": "TOP_SECRET_TOKEN_XYZ",
            "profiles": [
                {
                    "requested": "2025-11-25",
                    "negotiated": "2025-11-25",
                    "verdict": "pass",
                    "checks": [
                        {"rule": "lifecycle.revision", "status": "pass", "evidence": "initialized"},
                        {"rule": "catalog.tools", "status": "pass", "evidence": "catalog_page"},
                    ],
                },
                {
                    "requested": "2026-07-28",
                    "negotiated": None,
                    "verdict": "unsupported",
                    "checks": [
                        {"rule": "lifecycle.revision", "status": "unsupported", "evidence": "revision_unsupported"},
                    ],
                },
            ],
        }
        md = action.format_conformance_summary(sample, exit_code=1)
        self.assertIn("### Starling Conformance Check", md)
        self.assertIn("`fail` (exit `1`)", md)
        self.assertIn("`2025-11-25`", md)
        self.assertIn("2/2", md)
        self.assertIn("`lifecycle.revision`: unsupported (revision_unsupported)", md)
        self.assertNotIn("TOP_SECRET_TOKEN_XYZ", md)

    def test_run_summary_formats_metrics_and_gate_without_leaking_sensitive_fields(self):
        sample = {
            "status": "completed",
            "elapsed_ms": 1520,
            "reason": "SECRET_PATH_/internal/private/mcp",
            "run": {
                "name": "PRIVATE_CUSTOMER_WORKLOAD_NAME",
                "target_origin": "https://private.internal.corp",
            },
            "protocols": ["2025-11-25"],
            "calls": {
                "count": 200,
                "failed": 2,
                "p50_ms": 12.5,
                "p95_ms": 48.25,
                "p99_ms": 91.0,
            },
            "acceptance": {
                "status": "failed",
                "checks": [
                    {"metric": "error_rate", "expected": "<= 0%", "observed": 1.0, "unit": "%", "passed": False},
                    {"metric": "p95", "expected": "< 100ms", "observed": 48.25, "unit": "ms", "passed": True},
                ],
            },
            "assertions": [
                {"title": "SECRET_ASSERTION_TITLE", "status": "passed"},
                {"title": "ANOTHER_PRIVATE_LABEL", "status": "failed"},
            ],
        }
        md = action.format_run_summary(sample, exit_code=1)
        self.assertIn("### Starling Workload Run", md)
        self.assertIn("`completed` (exit `1`)", md)
        self.assertIn("`failed`", md)
        self.assertIn("1.00%", md)
        self.assertIn("48.25 ms", md)
        self.assertIn("91.00 ms", md)
        self.assertIn("`error_rate`", md)
        self.assertIn("1 passed, 1 failed (2 total)", md)
        for forbidden in (
            "SECRET_PATH_",
            "PRIVATE_CUSTOMER_WORKLOAD_NAME",
            "private.internal.corp",
            "SECRET_ASSERTION_TITLE",
            "ANOTHER_PRIVATE_LABEL",
        ):
            self.assertNotIn(forbidden, md)

    def test_performance_contract_table_from_summary_json(self):
        limits = [
            ("error_rate", "<= 1%", 0, "%"),
            ("p95", "< 1s 50ms", 95, "ms"),
            ("p99", "< 2s", 120, "ms"),
            ("min_requests", ">= 50", 60, "requests"),
            ("throughput", ">= 10 req/s", 12, "req/s"),
            ("initialize_success_rate", ">= 99%", 100, "%"),
            ("protocol_violations", "== 0", 0, "violations"),
            ("tool_error_rate", "< 1%", 0, "%"),
        ]
        secret = "PRIVATE_PAYLOAD"
        with TemporaryDirectory() as tmp:
            for status, passed, value, observed, result in [
                ("passed", True, 0, "0 %", "PASS"),
                ("failed", False, 5, "5 %", "FAIL"),
                ("incomplete", None, None, "no samples", "INCOMPLETE"),
            ]:
                with self.subTest(status=status):
                    checks = [
                        dict(metric=m, expected=e, observed=n, unit=u, passed=True, arguments=secret)
                        for m, e, n, u in limits
                    ]
                    checks[-1].update(passed=passed, observed=value)
                    report = {"acceptance": {"status": status, "checks": checks}, "prompt": secret,
                              "target": "https://example.test/" + secret}
                    (Path(tmp) / "summary.json").write_text(json.dumps(report), encoding="utf-8")
                    md = action.render_step_summary("run", Path(tmp), exit_code=int(not passed))
                    self.assertIn(f"#### Performance Contract\n\n**Status:** `{status}`", md)
                    self.assertIn("| Metric | Expected | Observed | Result |", md)
                    for m, e, n, u in limits[:-1]:
                        self.assertIn(f"| `{m}` | `{e}` | {n} {u} | `PASS` |", md)
                    self.assertIn(f"| `tool_error_rate` | `< 1%` | {observed} | `{result}` |", md)
                    self.assertNotIn(secret, md)

    def test_contract_summary_does_not_echo_unrecognized_report_values(self):
        secret = "https://example.test/private?token=SYNTHETIC"
        md = action.format_run_summary({
            "status": secret, "protocols": [secret],
            "acceptance": {"status": secret, "checks": [
                dict(metric=secret, expected=secret, observed=secret, unit=secret),
                dict(metric="p99", expected="< 10ms " + secret, observed=10, unit=secret),
            ]},
        })
        self.assertNotIn(secret, md)
        self.assertIn("| `unknown` | `-` | - | `INCOMPLETE` |", md)
        self.assertIn("| `p99` | `-` | - | `INCOMPLETE` |", md)

    def test_comparison_in_step_summary_uses_only_aggregate_fields_and_gate_verdicts(self):
        secret = "PRIVATE_PAYLOAD"
        comparison = {
            "schema_version": 1,
            "baseline": {"name": secret, "target_origin": "https://example.test/" + secret},
            "current": {"endpoint": secret},
            "operations": {secret: {}},
            "p50_ms": {"baseline": 10, "current": 12, "delta": 2, "change_pct": 20},
            "p95_ms": {"baseline": 20, "current": 19, "delta": -1, "change_pct": -5},
            "p99_ms": {"baseline": 20, "current": 20, "delta": 0, "change_pct": 0},
            "throughput_rps": {"baseline": 100, "current": 75, "delta": -25, "change_pct": -25},
            "error_rate_pct": {"baseline": 1, "current": 2, "delta": 1},
            "protocol_violations": {"baseline": 1, "current": 0, "delta": -1},
            "tool_error_rate_pct": {"baseline": None, "current": 0, "delta": None},
            "initialize_success_rate_pct": {"baseline": 100, "current": 100, "delta": 0},
        }
        with TemporaryDirectory() as tmp:
            report = Path(tmp)
            for status, passed, result in [("passed", True, "PASS"), ("failed", False, "FAIL"),
                                           ("incomplete", None, "INCOMPLETE")]:
                with self.subTest(status=status):
                    comparison["regression"] = {"status": status, "checks": [
                        dict(metric="p50_regression", expected="<= 25%" if passed else "< 20%",
                             baseline=10, current=12, unit="ms", measure="regression",
                             observed=20, observed_unit="%", passed=passed),
                        dict(metric=secret, expected=secret, unit=secret, passed=True),
                    ]}
                    (report / "summary.json").write_text(json.dumps({"comparison": comparison}),
                                                          encoding="utf-8")
                    md = action.render_step_summary("run", report, exit_code=int(not passed))
                    self.assertIn("#### Baseline Comparison", md)
                    self.assertIn(f"**Regression gate:** `{result}`", md)
                    self.assertIn(f"| `p50` | 10 ms | 12 ms | 2 ms | 20% | `{result}` |", md)
                    self.assertIn("| `throughput` | 100 req/s | 75 req/s | -25 req/s | -25% | - |", md)
                    self.assertIn("| `error_rate` | 1% | 2% | 1 pp | - | - |", md)
                    self.assertIn("| `protocol_violations` | 1 | 0 | -1 | - | - |", md)
                    self.assertIn("| `tool_error_rate` | - | 0% | - | - | - |", md)
                    self.assertNotIn(secret, md)

    def test_comparison_rejects_free_text_and_bounds_numeric_cells(self):
        secret = "PRIVATE_PROMPT"
        md = action.format_run_summary({"comparison": {
            "regression": {"status": secret, "checks": [
                {"metric": "p95_regression", "expected": secret, "unit": secret, "passed": secret},
            ]},
            "p95_ms": {"baseline": secret, "current": 10**400, "delta": float("inf"),
                       "change_pct": True},
        }})
        self.assertIn("| `p95` | - | - | - | - | `INCOMPLETE` |", md)
        self.assertNotIn(secret, md)

    def test_render_step_summary_handles_missing_summary_json_cleanly(self):
        with TemporaryDirectory(prefix="starling-summary-missing-") as tmp:
            md = action.render_step_summary("run", Path(tmp), exit_code=0)
            self.assertIsNotNone(md)
            self.assertIn("No `summary.json` report was written", md)


class EndToEndOrchestrationTests(unittest.TestCase):
    def test_run_action_writes_path_outputs_summary_and_preserves_nonzero_exit(self):
        with TemporaryDirectory(prefix="starling-e2e-test-") as tmp:
            root = Path(tmp)
            runner_temp = root / "runner-temp"
            runner_temp.mkdir()
            github_path = root / "GITHUB_PATH"
            github_output = root / "GITHUB_OUTPUT"
            github_summary = root / "GITHUB_STEP_SUMMARY"

            # Prepare a real tarball and matching SHA256SUMS.txt in memory/disk.
            release_dir = root / "release-mirror"
            release_dir.mkdir()
            tarball_name = "starling-0.5.1-x86_64-unknown-linux-gnu.tar.gz"
            tarball_src = make_tarball(
                release_dir / tarball_name,
                [("starling", b"fake-elf-binary", tarfile.REGTYPE, None)],
            )
            sums_src = release_dir / "SHA256SUMS.txt"
            sums_src.write_text(
                f"{sha256_bytes(tarball_src.read_bytes())}  {tarball_name}\n",
                encoding="utf-8",
            )

            def fake_downloader(url, dest, *, token="", timeout=60):
                filename = url.rsplit("/", 1)[-1]
                dest.write_bytes((release_dir / filename).read_bytes())
                return dest

            observed_calls = []

            def fake_runner(argv, **kwargs):
                observed_calls.append((list(argv), dict(kwargs.get("env") or {})))
                if argv[1:] == ["--version"]:
                    return subprocess.CompletedProcess(argv, 0, stdout="starling 0.5.1\n", stderr="")
                # Simulate a failed performance gate that still writes summary.json.
                report_dir = Path(argv[argv.index("--report") + 1])
                report_dir.mkdir(parents=True, exist_ok=False)
                (report_dir / "summary.json").write_text(
                    json.dumps({
                        "status": "completed",
                        "elapsed_ms": 1000,
                        "calls": {"count": 10, "failed": 1, "p50_ms": 5.0, "p95_ms": 12.0, "p99_ms": 15.0},
                        "acceptance": {"status": "failed", "checks": []},
                    }),
                    encoding="utf-8",
                )
                return subprocess.CompletedProcess(argv, 1)

            env = {
                "RUNNER_OS": "Linux",
                "RUNNER_ARCH": "X64",
                "RUNNER_TEMP": str(runner_temp),
                "GITHUB_PATH": str(github_path),
                "GITHUB_OUTPUT": str(github_output),
                "GITHUB_STEP_SUMMARY": str(github_summary),
                "INPUT_VERSION": "v0.5.1",
                "INPUT_COMMAND": "run",
                "INPUT_DEMO": "true",
                "INPUT_DURATION": "1s",
                "INPUT_SUMMARY": "true",
                "INPUT_GITHUB_TOKEN": "ghs_must_not_leak_to_starling",
            }

            rc = action.run_action(env=env, downloader=fake_downloader, runner=fake_runner)
            self.assertEqual(rc, 1)

            # PATH, outputs, and summary were all written even on gate failure.
            self.assertEqual(github_path.read_text(encoding="utf-8").strip(), str(runner_temp / "starling-bin"))
            outputs = dict(
                line.split("=", 1)
                for line in github_output.read_text(encoding="utf-8").splitlines()
                if "=" in line
            )
            self.assertEqual(outputs["version"], "0.5.1")
            self.assertEqual(outputs["binary-path"], str(runner_temp / "starling-bin" / "starling"))
            self.assertTrue(outputs["report-path"].startswith(str(runner_temp / "starling-report")))

            summary_text = github_summary.read_text(encoding="utf-8")
            self.assertIn("### Starling Workload Run", summary_text)
            self.assertIn("`failed`", summary_text)
            self.assertNotIn("ghs_must_not_leak_to_starling", summary_text)

            # Verify child process env was scrubbed of INPUT_* variables.
            self.assertEqual(len(observed_calls), 2)
            for _argv, child_env in observed_calls:
                self.assertFalse(any(k.startswith("INPUT_") for k in child_env))


if __name__ == "__main__":
    unittest.main()
