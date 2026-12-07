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
    uses: monk-eee/starling@v0.6.0
    with:
      version: '0.6.0'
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
    uses: monk-eee/starling@v0.6.0
    with:
      version: '0.6.0'
      command: check
      url: 'http://127.0.0.1:8081/mcp'
      all-protocols: 'true'
```

You can also pass `config: starling.yaml` (with an optional named `endpoint`), or `demo: 'true'` to run against Starling's built-in loopback fixture for self-tests and onboarding.

### 3. Performance gate (`command: run`)

Run a workload file with acceptance criteria (see [examples/performance-gate.yaml](../examples/performance-gate.yaml)) in headless mode. When any `assert:` rule fails, Starling exits nonzero, the Action still publishes the Job Summary and `report-path` output, and the workflow step fails:

```yaml
steps:
  - uses: actions/checkout@v4
  - id: perf
    uses: monk-eee/starling@v0.6.0
    with:
      version: '0.6.0'
      command: run
      config: examples/performance-gate.yaml
      duration: '15s'
      format: 'html,json,junit'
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

For reproducible CI, pin the Action to an immutable release tag (such as `monk-eee/starling@v0.6.0`, available once the `v0.6.0` release tag is published) or a full 40-character commit SHA (`monk-eee/starling@<commit-sha>`). Keep `version` pinned to an explicit release (e.g. `'0.6.0'`) unless you intentionally want `version: 'latest'` to resolve the newest GitHub Release at runtime.

## Inputs

| Input | Default | Description |
| --- | --- | --- |
| `version` | `'0.6.0'` | Release version to install (`0.6.0`, `v0.6.0`, or `latest`). |
| `command` | `'setup'` | Action mode: `setup`, `check`, or `run`. Any other value is rejected. |
| `url` | `''` | Target MCP HTTP/HTTPS URL (`command: check` only). |
| `config` | `''` | Path to a workload YAML/TOML file (`command: check` or `run`). |
| `endpoint` | `''` | Named endpoint from `target.endpoints` (for `check`, requires `config`; disallowed with `demo: 'true'`). |
| `protocol` | `''` | MCP protocol revision, or a comma-separated list for `command: check`. |
| `all-protocols` | `'false'` | Check every supported Streamable HTTP revision independently (`command: check` only; mutually exclusive with `protocol`). |
| `demo` | `'false'` | Run against Starling's built-in loopback fixture (`command: check` or `run`). |
| `duration` | `''` | Duration override such as `10s` (`command: run` only). |
| `report` | `''` | Output report directory path (must not already exist; defaults to a fresh path under `$RUNNER_TEMP/starling-report` for `check` and `run`). |
| `format` | `''` | Comma-separated report formats such as `html,json,junit` (`command: run` only). |
| `summary` | `'true'` | Append a Markdown summary to `$GITHUB_STEP_SUMMARY` from `conformance.json` or `summary.json`. |
| `github-token` | `${{ github.token }}` | Optional token sent only to GitHub API `latest` lookup and `github.com` release download requests to avoid rate limits. |

## Outputs

| Output | Description |
| --- | --- |
| `version` | Installed Starling release version without a leading `v` (for example `0.6.0`). |
| `binary-path` | Full path to the installed `starling` executable (`$RUNNER_TEMP/starling-bin/starling`). |
| `report-path` | Output report directory path (empty when `command: setup`). |

## Security and privacy guarantees

- **Mandatory SHA-256 verification:** Every run downloads `SHA256SUMS.txt` alongside `starling-<version>-<target>.tar.gz` and verifies the tarball's SHA-256 digest before extraction. Missing or mismatched checksums fail the step immediately.
- **Safe archive extraction:** Every tar entry is inspected before extraction. Absolute paths, `..` traversal segments, symlinks, hardlinks, and device nodes are rejected. Only the single regular `starling` binary file is extracted, marked executable (`0755`), and verified with `starling --version`.
- **No shell injection:** All Action inputs flow through `env:` into a zero-dependency Python 3 stdlib script (`.github/action/starling_action.py`) that executes `starling` via `subprocess.run(..., shell=False)` with a scrubbed child environment (without `INPUT_GITHUB_TOKEN`).
- **Privacy-safe Job Summary:** In line with [ADR-0004](./adr.d/0004-keep-payloads-out-of-results.md), `$GITHUB_STEP_SUMMARY` renders only allowlisted public verdicts, aggregate call counts, latency percentiles (`p50`/`p95`/`p99`), and acceptance/conformance rule statuses—never workload payloads, request arguments, auth headers, secrets, or full target paths.

## Maintainer guide: publishing to GitHub Marketplace

Once this Action is merged to `main` and tagged in a release (for example `v0.6.0` — see [CHANGELOG.md](../CHANGELOG.md) and [QUICKSTART.md](../QUICKSTART.md)):

1. Open **Releases** on `monk-eee/starling` and edit (or draft) the GitHub Release for the new tag (e.g. `v0.6.0`).
2. Check **"Publish this Action to the GitHub Marketplace"** in the release form. GitHub validates root [action.yml](../action.yml) (`name`, `description`, `branding`, `inputs`, `outputs`, `runs`).
3. Choose the Marketplace categories (recommended: primary **Testing**, secondary **Continuous integration**).
4. Confirm the release assets (`starling-<version>-<target>.tar.gz` and `SHA256SUMS.txt`) are attached by the Release workflow, then click **Publish release**.
5. Optionally update a floating major tag (such as `v0`) only if you decide to offer a moving major-version alias; otherwise recommend exact release tags or commit SHAs.
