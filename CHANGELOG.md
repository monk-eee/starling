# Changelog

User- and operator-visible changes to Starling. New changes go in
[changelog.d](changelog.d/README.md) until release preparation. Published
versions are available from [GitHub Releases](https://github.com/monk-eee/starling/releases).

## Unreleased

## 0.8.0 - 2026-12-08

### Added

- Attach official MCP server conformance results to a workload report with
  `starling run --upstream-conformance <PATH>`. Pass the suite's output
  directory or a single `checks.json`. Starling rejects missing or malformed
  results before sending requests. It writes `upstream-conformance.json`,
  includes the verdict in the JSON summary and JUnit report, and shows the
  checks in the offline HTML report's Upstream MCP Conformance panel. With
  `--assert`, a failed upstream check fails the run after the report is saved.
- The GitHub Action accepts the same results through `upstream-conformance`.
  Its Job Summary shows the verdict, counts and a bounded list of failing check
  IDs without raw diagnostics. Copy the [two-stage CI workflow](examples/workflows/mcp-qualification.yml)
  to run the official suite first, then check workload assertions and baseline
  regressions against the same server.

### Changed

- The GitHub Action installs Starling `0.8.0` by default.

## 0.7.0 - 2026-12-08

### Added

- MCP-aware workload performance contracts, scoped by the proposed
  [ADR-0010](docs/adr.d/0010-product-boundary-and-contracts.md) product
  boundary (upstream MCP conformance first, then Starling for workload
  correctness and performance under load). The `assert:` mapping can now gate
  `throughput`, `initialize_success_rate` (handshake success),
  `protocol_violations` and `tool_error_rate` alongside `error_rate`, `p95`,
  `p99` and `min_requests`, with per-rule results in the CLI, JSON summary and
  JUnit report. `starling run --assert` requires a workload contract before
  starting, so a missing contract fails the run instead of silently skipping
  the gate.
- Baseline comparison and regression detection. `starling run --baseline
  <PATH>` compares a run with a saved report directory or `summary.json` and
  writes `comparison.json` with baseline, current and delta values for latency
  percentiles, throughput, error rates, protocol violations and handshake
  success. Optional `baseline:` regression rules gate the exit status and JUnit
  report, the offline HTML report shows a baseline comparison panel, and
  `starling compare` diffs two saved reports without sending requests.
- GitHub Action `assert` input: set `assert: 'true'` with `command: run` to
  pass `--assert` and fail a workload run whose contract is missing. The Job
  Summary shows each performance contract threshold, observation and verdict.
  The input defaults to off.
- GitHub Action `baseline` input: pass a saved baseline `summary.json` or
  report directory to a workload run (`--baseline`). The Job Summary shows
  aggregate metric changes and regression verdicts without exposing run names
  or targets. Leaving `baseline` empty keeps the invocation unchanged.
- A [two-stage CI workflow](docs/GITHUB-ACTION.md#two-stage-ci-workflow) guide:
  run the official MCP conformance framework first, then Starling under load.

### Changed

- The GitHub Action installs Starling `0.7.0` by default.

## 0.6.0 - 2026-12-07

### Added

- Origin-scoped HTTPS bearer authentication for MCP targets
  ([ADR-0007](docs/adr.d/0007-target-authentication.md)) via local workload
  `target.auth` (`bearer_env` and exact HTTPS `origin`, plus optional
  `endpoint`) or `--bearer-env` / `--auth-origin` CLI flags on `run`, `check`,
  `bird`, and `validate`. Target credentials resolve only on the host executing
  requests, reject literal tokens, arbitrary headers, plaintext `http://`,
  redirects, browser YAML uploads, cross-origin or cross-endpoint reuse, and
  `STARLING_FLOCK_*`/`OTEL_*` variables, classify HTTP 401/403 denials as
  `auth` failures without anonymous fallback, and never appear in diagnostics,
  reports, live frames, or OTLP telemetry.
- Composite GitHub Action ([action.yml](action.yml)) for Linux and macOS
  (`x86_64` and `arm64`) runners that installs a SHA-256-verified Starling
  release binary onto `PATH` and optionally runs `starling check` or
  `starling run` (including `--demo` self-tests) with a privacy-safe Markdown
  Job Summary (`$GITHUB_STEP_SUMMARY`). See
  [docs/GITHUB-ACTION.md](docs/GITHUB-ACTION.md) for workflow examples,
  inputs/outputs, and Marketplace publishing steps.

## 0.5.1 - 2026-12-07

### Added

- Homebrew installation via `brew install monk-eee/tap/starling` and automated
  prebuilt release tarballs for macOS (`aarch64`, `x86_64`) and Linux
  (`aarch64`, `x86_64`) in the tag-driven
  [release workflow](.github/workflows/release.yml) once the `v0.5.1` release
  tag is published. Tag releases upload per-target `.tar.gz` archives,
  `SHA256SUMS.txt`, and a rendered `starling.rb` formula (validated by
  [tests/render_homebrew_formula.py](tests/render_homebrew_formula.py) and
  [tests/test_render_homebrew_formula.py](tests/test_render_homebrew_formula.py))
  to GitHub Releases, and automatically update `monk-eee/homebrew-tap` when the
  optional `HOMEBREW_TAP_TOKEN` repository secret is configured.

### Changed

- Updated [README.md](README.md) with crates.io, CI, release, and MIT license
  badges plus inline `brew install` and `cargo install` quickstart commands,
  and aligned remaining telemetry documentation across [README.md](README.md)
  and [QUICKSTART.md](QUICKSTART.md) with Protobuf-over-HTTP/1.1 flock
  telemetry.

## 0.5.0 - 2026-12-04

### Added

- Starling is now prepared for crates.io publication as `starling-flock`,
  installing the `starling` CLI binary (`cargo install --locked starling-flock`
  once the `v0.5.0` release tag is published) with no Node.js or npm
  prerequisite at install time. `Cargo.toml` defines an explicit `include`
  allowlist that bundles the freshly built `web/dist/index.html` dashboard and
  public fixture examples while excluding local workloads, keys, and
  `web/node_modules/`. CI verifies `.crate` packaging and installs from the
  packed archive without Node.js, and the tag-driven
  [release workflow](.github/workflows/release.yml) publishes `starling-flock`
  to crates.io via Trusted Publishing (OIDC).
- Added two safe, synthetic built-in fixture examples
  ([examples/case-assertions.yaml](examples/case-assertions.yaml) for
  once-per-case `assert_match` verification and
  [examples/performance-gate.yaml](examples/performance-gate.yaml) for a
  low-load conformance and performance gate) plus
  [examples/README.md](examples/README.md) with copy-paste commands for
  starting the fixture, validating offline, running with fresh report
  directories, and keeping local workloads out of Git.

### Changed

- Starling now runs natively on the Oxidizer Arty async runtime with zero Tokio
  dependencies across default, optional (`otlp`), build, and test graphs.
  Streamable HTTP MCP traffic uses a minimal dispatch-only Oxidizer `fetch`
  custom transport over native HTTP/1.1 and `rustls` (preserving all four
  supported MCP revisions, SSE streaming, bounded response limits, and no
  implicit retries, redirects, proxies, or payload telemetry). Internal
  Starling-to-Starling bird telemetry and conformance collection
  ([proto/flock.proto](proto/flock.proto)) now use Protobuf over HTTP/1.1 with
  mutual TLS on non-loopback listeners; upgrade controllers and birds together
  when connecting across hosts.

## 0.4.0 - 2026-11-24

### Added

- [Run every case and check its answer](README.md#run-every-case-and-check-its-answer).
  Set `run.mode: once` to run each configured case exactly once; an incomplete
  suite cannot pass. Use `assert_match` to require all field rules to match
  the same ranked result. The live dashboard, offline HTML and JSON/YAML
  summaries show each case's expected result, verdict and last match rank.
  Weighted sampling remains the default.
- [Choose workload report formats](README.md#choose-workload-report-formats):
  HTML, JSON, YAML, CSV or JUnit via `--format`, workload `report.formats`
  or the dashboard. Headless `run` and `demo` can emit one document with
  `--stdout`. Without a selection, Starling still saves the original seven
  files. Finished live runs also offer individual downloads.

### Fixed

- Loading a YAML workload in the dashboard now confirms the filename and
  run name. Rejected files show an error beside the input and leave the
  current workload in place. YAML can also be pasted; neither action starts
  the run.

## 0.3.0 - 2026-11-23

### Added

- [Check or load-test a hosted MCP endpoint](README.md#configure-a-workload)
  over HTTP or HTTPS. One-shot checks accept the URL directly; headless
  runs, dashboard runs and independent birds use the same workload file.
  HTTPS verifies the certificate chain and hostname using the client's
  platform trust store. No extra build feature is needed.

### Changed

- `starling check --url` allows 15 seconds per operation, including session
  startup, rather than inheriting the local starter's three-second timeout.
  A check using `--config` still honors the workload's `load.timeout`.

MCP target requests are anonymous. [Client authentication](docs/adr.d/0007-target-authentication.md)
is proposed, not part of this release. The dashboard listener remains local;
flock credentials and OTLP settings do not change.

## 0.2.0 - 2026-11-23

### Added

- [Performance acceptance gates](README.md#use-conformance-and-performance-as-deployment-gates)
  for `starling run`. Set any combination of `error_rate`, `p95`, `p99`, and
  `min_requests` in the workload's `assert` block. Starling evaluates the
  final scheduled requests after drain, excluding setup and discovery.
- The CLI exits nonzero if a configured gate fails or is incomplete. The
  summary and offline dashboard show each threshold, its observed value and
  result; JUnit includes the gate verdict. Conformance checks remain separate,
  and workloads without thresholds keep their previous behavior.

## 0.1.0 - 2026-11-21

First public source release. Follow the [quickstart](QUICKSTART.md#install-the-cli)
to build the embedded dashboard and install the CLI.

### Added

- An installable CLI with a self-contained MCP demo, YAML/TOML starter
  workloads, validation, headless execution and a live browser dashboard.
- Named tool and prompt requests, assertions, local endpoint selection and
  dashboard YAML import. Loading a file previews the workload without
  contacting the target.
- Standalone offline HTML, JSON, CSV and JUnit reports saved in a fresh
  directory for each run.
- A live flock view for independent birds. Select a bird to see its
  heartbeats, request counts and latency. Cross-host reporting uses mutual
  TLS; a heartbeat does not give the controller permission to assign work.
- [MCP protocol selection](README.md#test-an-mcp-protocol-revision) in the
  GUI, YAML/TOML or CLI. Choose `auto` or pin `2025-03-26`, `2025-06-18`,
  `2025-11-25` or `2026-07-28` over Streamable HTTP. A pinned run fails
  rather than silently accepting a different revision. Reports separate the
  requested revision from those negotiated by established sessions.
- A versioned one-shot conformance profile and a finite gRPC collector.
  Run `starling check --demo --all-protocols` or `starling collect --demo-birds 2`
  for per-rule evidence. The dashboard can check the selected or all revisions
  and download JSON without starting a load test. Missing worker evidence,
  unsupported revisions and inconclusive checks cannot produce a fleet pass.
- Structured lifecycle logs on stderr. An optional [OTLP/HTTP build](developer.md#process-telemetry)
  exports correlated run spans, logs, request counts and latency histograms
  to a collector selected by the operator.
- Separate [Rust and browser coverage reports](developer.md#measure-test-coverage)
  in CI, and [opt-in pre-commit checks](CONTRIBUTING.md#optional-pre-commit-hook)
  for formatting, staged changes and public files.

### Changed

- Building from source requires Rust 1.99 or newer; the checkout and Docker
  builder pin Rust 1.99.1.
- New workloads add no wait between requests by default. Existing positive
  waits are preserved; use `--wait 0` to override one.
- The flock distinguishes **reporting** from **running**. Missed heartbeats
  make a bird stale rather than counting a workload failure.

### Fixed

- On macOS and Linux, SIGTERM follows the graceful stop path so a container
  allowed to drain can write its partial report.
