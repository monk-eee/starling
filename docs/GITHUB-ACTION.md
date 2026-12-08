# GitHub Action (`monk-eee/starling`)

Starling ships a composite GitHub Action in [action.yml](../action.yml) that installs a SHA-256-verified `starling` release binary onto `PATH` and optionally runs MCP Streamable HTTP conformance checks (`command: check`) or headless workload performance gates (`command: run`).

## Supported runners

The Action downloads prebuilt release archives for all four Starling release targets:

| Runner OS | Runner Arch | Release target |
| --- | --- | --- |
| Linux (`ubuntu-latest`) | `X64` | `x86_64-unknown-linux-gnu` |
| Linux (`ubuntu-24.04-arm`) | `ARM64` | `aarch64-unknown-linux-gnu` |
| macOS (`macos-15-intel`) | `X64` | `x86_64-apple-darwin` |
| macOS (`macos-latest`) | `ARM64` | `aarch64-apple-darwin` |

Windows runners are not supported by prebuilt release tarballs; on Windows, install from crates.io with `cargo install --locked starling-flock`.

## Usage examples

### 1. Setup only (`command: setup`)

Install `starling` onto `PATH` and invoke it directly in subsequent workflow steps:

```yaml
steps:
  - uses: actions/checkout@v4
  - id: starling
    uses: monk-eee/starling@v0.8.0
    with:
      version: '0.8.0'
      command: setup
  - run: |
      starling --version
      starling validate --config starling.yaml
```

### 2. MCP conformance gate (`command: check`)

Check a running Streamable HTTP MCP server across every supported protocol revision:

```yaml
steps:
  - uses: actions/checkout@v4
  - id: conformance
    uses: monk-eee/starling@v0.8.0
    with:
      version: '0.8.0'
      command: check
      url: 'http://127.0.0.1:8081/mcp'
      all-protocols: 'true'
```

You can also pass `config: starling.yaml` (with an optional named `endpoint`), or `demo: 'true'` to run against Starling's built-in loopback fixture for self-tests and onboarding.

### 3. Performance gate (`command: run`)

Run a workload with an `assert:` mapping in headless mode (see the [performance gate example](../examples/performance-gate.yaml)). When a rule fails, Starling exits nonzero and the Action still publishes the Job Summary and `report-path`. Set `assert: 'true'` so a missing contract fails the run (`starling run --assert`) rather than silently skipping the gate:

```yaml
steps:
  - uses: actions/checkout@v4
  - id: perf
    uses: monk-eee/starling@v0.8.0
    with:
      version: '0.8.0'
      command: run
      config: starling.yaml
      assert: 'true'
      duration: '15s'
      format: 'html,json,junit'
```

The contract can gate `error_rate`, `p95`, `p99`, `min_requests`, `throughput`
(requests per second), `initialize_success_rate` (successful handshakes),
`protocol_violations` (count), and `tool_error_rate`. The last four criteria,
`assert`, and `baseline` need a `v0.7.0` or later CLI; if you pin `version` to
an older release, use only the first four criteria and leave `assert` and
`baseline` unset.

For a pull request regression gate, save a completed reference run's
`summary.json` and configure `baseline:` regression limits in `starling.yaml`
alongside its `assert:` contract. Without regression limits, the baseline
comparison is informational:

```yaml
on: pull_request
jobs:
  regression:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: monk-eee/starling@v0.8.0
        with:
          version: '0.8.0'
          command: run
          config: starling.yaml
          assert: 'true'
          baseline: baselines/prod-summary.json
          format: json
```

### 4. Uploading report artifacts (even on gate failure)

Use `if: always()` with `steps.<id>.outputs.report-path` so generated HTML, JSON, CSV, and JUnit artifacts remain downloadable when a conformance or performance gate fails:

```yaml
  - name: Upload Starling report
    if: always() && steps.perf.outputs.report-path != ''
    uses: actions/upload-artifact@v4
    with:
      name: starling-report
      path: ${{ steps.perf.outputs.report-path }}
      if-no-files-found: error
```

### 5. Pinning the Action version

Choose one of these references in `uses:`:

| Reference | Moves? | Use it when |
| --- | --- | --- |
| `monk-eee/starling@v0.8.0` (exact release) | Never | You want reproducible builds. **Recommended.** |
| `monk-eee/starling@v0` (floating major tag) | Yes, to each new stable `v0.x.y` release | You want new `v0` releases automatically. |
| `monk-eee/starling@<commit-sha>` (full 40-character SHA) | Never | Your policy requires immutable commit pins. |

The release workflow moves `v0` to the released commit after it publishes each
stable `v0.x.y`, once the initial `v0` tag exists. It only moves the tag forward.
Rerunning an older release leaves it unchanged. Before `v1.0`, a minor `v0.x`
release may change inputs or behavior, so `@v0` can pick up such a change
without a change to your workflow. Pin the exact release if a CI run must be
repeatable, and update it deliberately (for example, with Dependabot).

Keep `version` pinned to an explicit release (e.g. `'0.8.0'`) unless you intentionally want `version: 'latest'` to resolve the newest GitHub Release at runtime. The Action ref and the `version` input are independent: `@v0` does not change which CLI `version` installs.

## Two-stage CI workflow

The [official MCP Conformance Test Framework](https://github.com/modelcontextprotocol/conformance)
checks upstream spec compliance. Only after that passes, use Starling to check
that *your workload* still returns correct results and meets its thresholds at
the configured concurrency. `starling check` is a bounded protocol smoke test,
not a substitute for stage 1 (see [ADR-0010](adr.d/0010-product-boundary-and-contracts.md)).

Add these steps to the same Linux job after checkout, `npm ci` (with the
conformance package pinned in your dev dependencies), and starting your test
server. Point `starling.yaml` at that same ready server; configure concurrent
users, per-case assertions, and a nonempty `assert:` mapping using the
criteria above or a subset of them.

```yaml
- name: 'Stage 1: upstream MCP server conformance'
  run: npx --no-install @modelcontextprotocol/conformance server --url http://127.0.0.1:8081/mcp -o conformance-results
- name: 'Stage 2: workload correctness and performance under load'
  id: perf
  uses: monk-eee/starling@v0.8.0
  with:
    command: run
    version: '0.8.0'
    config: starling.yaml
    upstream-conformance: conformance-results
    assert: 'true'
    format: 'html,json,junit'
```

Keep the default success condition on stage 2 so a failed compliance test
stops the pipeline before load starts. Use `if: always()` only on the report
upload as shown above.

For a complete example with a baseline, copy the [two-stage qualification workflow](../examples/workflows/mcp-qualification.yml).
Stage 1 saves official server results with `-o conformance-results`. Stage 2
passes that directory to Starling alongside the baseline and uploads only the
Starling HTML/JSON/JUnit report, not raw upstream evidence. With JSON enabled,
the Job Summary shows the upstream verdict, scenario totals, check counts and
wire schema failures. For failed checks it lists up to five failing scenario
identifiers with up to five check IDs each; free-form diagnostics are omitted.

Importing upstream results requires both the Action input `upstream-conformance`
and the CLI flag `--upstream-conformance`, available from `v0.8.0`.

## Inputs

| Input | Default | Description |
| --- | --- | --- |
| `version` | `'0.8.0'` | Release version to install (`0.8.0`, `v0.8.0`, or `latest`). |
| `command` | `'setup'` | Action mode: `setup`, `check`, or `run`. Any other value is rejected. |
| `url` | `''` | Target MCP HTTP/HTTPS URL (`command: check` only). |
| `config` | `''` | Path to a workload YAML/TOML file (`command: check` or `run`). |
| `endpoint` | `''` | Named endpoint from `target.endpoints` (for `check`, requires `config`; disallowed with `demo: 'true'`). |
| `protocol` | `''` | MCP protocol revision, or a comma-separated list for `command: check`. |
| `all-protocols` | `'false'` | Check every supported Streamable HTTP revision independently (`command: check` only; mutually exclusive with `protocol`). |
| `demo` | `'false'` | Run against Starling's built-in loopback fixture (`command: check` or `run`). |
| `assert` | `'false'` | Require a configured performance contract (`--assert`); valid only with `command: run` and without demo. Requires `v0.7.0` or later. |
| `baseline` | `''` | Saved baseline `summary.json` or report directory (`--baseline`); valid only with `command: run` and without demo. Requires `v0.7.0` or later. |
| `upstream-conformance` | `''` | Official server results directory or `checks.json` file (`--upstream-conformance`); `command: run` only, without demo. Requires `v0.8.0+`. |
| `duration` | `''` | Duration override such as `10s` (`command: run` only). |
| `report` | `''` | Output report directory path (must not already exist; defaults to a fresh path under `$RUNNER_TEMP/starling-report` for `check` and `run`). |
| `format` | `''` | Comma-separated report formats such as `html,json,junit` (`command: run` only). |
| `summary` | `'true'` | Append a Markdown summary to `$GITHUB_STEP_SUMMARY` from `conformance.json` or `summary.json`. |
| `github-token` | `${{ github.token }}` | Optional token sent only to GitHub API `latest` lookup and `github.com` release download requests to avoid rate limits. |

## Outputs

| Output | Description |
| --- | --- |
| `version` | Installed Starling release version without a leading `v` (for example `0.8.0`). |
| `binary-path` | Full path to the installed `starling` executable (`$RUNNER_TEMP/starling-bin/starling`). |
| `report-path` | Output report directory path (empty when `command: setup`). |

## Security and privacy guarantees

- **Mandatory SHA-256 verification:** Every run downloads `SHA256SUMS.txt` alongside `starling-<version>-<target>.tar.gz` and verifies the tarball's SHA-256 digest before extraction. Missing or mismatched checksums fail the step immediately.
- **Safe archive extraction:** Every tar entry is inspected before extraction. Absolute paths, `..` traversal segments, symlinks, hardlinks, and device nodes are rejected. Only the single regular `starling` binary file is extracted, marked executable (`0755`), and verified with `starling --version`.
- **No shell injection:** All Action inputs flow through `env:` into a zero-dependency Python 3 stdlib script (`.github/action/starling_action.py`) that executes `starling` via `subprocess.run(..., shell=False)` with a scrubbed child environment (without `INPUT_GITHUB_TOKEN`).
- **Privacy-safe Job Summary:** In line with [ADR-0004](./adr.d/0004-keep-payloads-out-of-results.md), `$GITHUB_STEP_SUMMARY` renders only allowlisted public verdicts, aggregate call counts, latency percentiles (`p50`/`p95`/`p99`), and acceptance/conformance rule statuses—never workload payloads, request arguments, auth headers, secrets, or full target paths.
- Any `acceptance` block in `summary.json` adds a **Performance Contract** table with the expected threshold, observation and unit, and `PASS`, `FAIL`, or `INCOMPLETE` for each rule. This does not require the `assert` input; include `json` in the selected report formats.
- A `comparison` block adds a **Baseline Comparison** table with aggregate baseline and current values, deltas, and any regression verdicts. Latency and throughput include relative changes when available; rate deltas are in percentage points (`pp`). Run names, target URLs, and per-operation labels are omitted.

## Maintainer guide: publishing to GitHub Marketplace

Once this Action is merged to `main` and tagged in a release (for example `v0.8.0` — see [CHANGELOG.md](../CHANGELOG.md) and [QUICKSTART.md](../QUICKSTART.md)):

1. Open **Releases** on `monk-eee/starling` and edit (or draft) the GitHub Release for the new tag (e.g. `v0.8.0`).
2. Check **"Publish this Action to the GitHub Marketplace"** in the release form. GitHub validates root [action.yml](../action.yml) (`name`, `description`, `branding`, `inputs`, `outputs`, `runs`).
3. Choose the Marketplace categories (recommended: primary **Testing**, secondary **Continuous integration**).
4. Confirm the release assets (`starling-<version>-<target>.tar.gz` and `SHA256SUMS.txt`) are attached by the Release workflow, then click **Publish release**.
5. The Release workflow moves the floating major tag (`v<MAJOR>`, such as `v0`) to the released commit through the Git refs API. It only does this for the newest stable `vMAJOR.MINOR.PATCH` in that major series. If the Homebrew or GitHub Release step fails, the tag stays where it was. Floating tags never trigger the Release workflow, because it only matches `v*.*.*` tags.
