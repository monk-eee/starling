# Starling public examples

Every file in this directory uses synthetic inputs against Starling's built-in
loopback fixture (`http://127.0.0.1:8081/mcp`). No credentials, API keys, or
external services are required.

## Choose an example

| Example | Mode | What it demonstrates | Use it when you want to… |
|---|---|---|---|
| `starling demo` (no file) | Weighted (`15s` default) | Built-in fixture + runner in one command | Verify an install or watch live birds without starting a second terminal |
| [local.yaml](local.yaml) | Weighted (`30s`, 2 users) | `tools/call`, `tools/list`, `prompts/get`, annotated options | Start from a commented YAML workload template |
| [local.toml](local.toml) | Weighted (`30s`, 2 users) | `echo` and `status` tool weights in TOML | Author a workload in TOML instead of YAML |
| [case-assertions.yaml](case-assertions.yaml) | Once-per-case (`mode: once`, 1 user) | `assert_exists` and `assert_match` (including `markdown: true`) across `status`, `echo`, `tools/list`, and `prompts/get` | Run a deterministic test suite and verify response content |
| [performance-gate.yaml](performance-gate.yaml) | Weighted (`5s`, 2 users) | `conformance.revisions`, `assert` performance thresholds, and `report.formats` (`html`, `json`, `junit`) | Practice a two-step conformance + performance deployment gate |

## Fastest start: self-contained demo

If you do not want to start a separate fixture terminal yet, `starling demo`
starts its own ephemeral loopback fixture, runs the bundled workload, and
saves a fresh report under `out/`:

```sh
starling demo --duration 5s
```

For the live browser dashboard with two local birds:

```sh
starling demo --web --birds 2
```

## Run a workload example step by step

All commands below work on macOS and Linux with `starling` installed on `PATH`
(see [QUICKSTART.md](../QUICKSTART.md#install-the-cli)).

### 1. Start the built-in loopback fixture

**Terminal 1:**

```sh
starling fixture
```

Leave it running. It listens on `http://127.0.0.1:8081/mcp` and exposes three
synthetic tools (`echo`, `status`, `reject`) plus the `ask` prompt.

### 2. Validate offline (no network requests)

**Terminal 2:**

```sh
starling validate --config examples/local.yaml
starling validate --config examples/local.toml
starling validate --config examples/case-assertions.yaml
starling validate --config examples/performance-gate.yaml
```

`validate` checks syntax, limits, JSON Pointers, regexes, and gate thresholds
without contacting any server.

### 3. Run an example with a fresh report directory

Starling never overwrites an existing report directory. Omit `--report` for a
unique directory under `out/`, or pass a **new** path:

```sh
# Once-per-case assertion suite
starling run --config examples/case-assertions.yaml --headless --report out/case-assertions

# Introductory weighted load (shortened from 30s to 5s via CLI override)
starling run --config examples/local.yaml --headless --duration 5s --report out/local-yaml
```

To stream a single machine-readable summary to stdout while keeping logs on
stderr:

```sh
starling run --config examples/case-assertions.yaml --headless --stdout yaml --report out/case-assertions-yaml
```

### 4. Run the conformance + performance deployment gate

[performance-gate.yaml](performance-gate.yaml) configures both
`conformance.revisions` and `assert` rules so one file drives both checks:

```sh
set -eu
starling check --config examples/performance-gate.yaml --report out/gate-conformance
starling run --config examples/performance-gate.yaml --headless --report out/gate-workload
```

`starling check` here is a smoke test. For upstream spec compliance followed
by workload correctness under concurrency, use the [two-stage CI workflow](../docs/GITHUB-ACTION.md#two-stage-ci-workflow).
With `v0.6.0`, limit the workload's `assert:` mapping to `error_rate`, `p95`,
`p99`, and `min_requests`. On `main` (next release, `v0.7.0+`), it also accepts
`throughput`, `initialize_success_rate`, `protocol_violations`, and `tool_error_rate`.
Add `--assert` to the `run` command to fail if the contract is missing; the
matching Action input is `assert: 'true'`. Neither is needed to evaluate rules
already present in the file.

## Where outputs live

- By default, reports are written to a unique `out/run-…/` directory, or to the
  exact `--report PATH` you pass.
- Default workload formats write `index.html` (offline dashboard),
  `summary.json`, `run.json`, `timeseries.json`, `operations.csv`,
  `errors.csv`, and `junit.xml`. [performance-gate.yaml](performance-gate.yaml)
  selects `html`, `json`, and `junit` via `report.formats`; `starling check`
  writes `conformance.json`.
- Open `<report-dir>/index.html` in a browser to inspect saved charts, case
  assertions, and acceptance verdicts offline.
- `/out/` is ignored by Git—keep generated reports and raw results out of
  commits and pull requests.

## Adapting examples safely

- **Permission required:** only point `target.url` or `target.endpoints` at MCP
  servers you own or have explicit permission to test.
- **No real credentials or private data:** never put API keys, tokens,
  credentials in URLs, private prompts, internal paths, or raw target responses
  in shared configs. For an authenticated HTTPS MCP target, reference a local
  environment variable with `target.auth` (`bearer_env` and exact HTTPS
  `origin`) or pass `--bearer-env VAR --auth-origin https://host[:port]` on the
  machine running Starling. Treat `run.name`, `task.name`, `task.title`,
  `assert_match.label`, and endpoint aliases as **public**—Starling copies them
  into reports.
- **Keep local workloads local:** run `starling init my-service.yaml` outside
  the clone, or copy an example to a new filename under `examples/` (for
  example `examples/my-service.yaml`). Git ignores every path under `examples/`
  except the explicit per-file public allowlist in [.gitignore](../.gitignore),
  and the optional [pre-commit hook](../.pre-commit-config.yaml) rejects
  unallowlisted paths even if force-added.
