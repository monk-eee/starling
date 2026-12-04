# ADR-0008: Replace Tokio with Oxidizer and native transports

**Status:** Proposed · **Proposed:** 2026-12-04 · **Acceptance:** Not recorded.

## Context and scope

The requested direction is to replace Tokio and related infrastructure with
[Microsoft Oxidizer](https://github.com/microsoft/oxidizer), while retaining a
usable, shareable way to get started. Oxidizer is a collection of crates, not
a drop-in replacement for every component of Starling's network stack.
The user requires a fully Tokio-free implementation and explicitly rejects
compatibility bridges. This record defines that implementation target and
its verification; it does not record maintainer acceptance, an implemented
migration, benchmark results, or a release.

The baseline is `main` at `e412315bbfaf8ed35c18267879d20f2c2cc1c569`.
The [developer guide](../../developer.md) and
[public fixture workload](../../examples/local.yaml) describe current
behavior; future interfaces in the specification are not migration inputs.
The [manifest](../../Cargo.toml) currently declares:

| Boundary | Current implementation and migration constraint |
|---|---|
| Application runtime | [`main`](../../src/main.rs) uses `#[tokio::main]`. Tokio 1 enables macros, multi-thread runtime, networking, processes, signals, synchronization and time; `tokio-stream` and `tokio-util` are also direct dependencies. |
| Workload scheduling | [`runner`](../../src/runner.rs) uses watch channels, task joining, timers and cancellation. Runtime ownership must move here, not just at the entry-point macro. |
| MCP | [`Session`](../../src/mcp.rs) uses rmcp 3.11 and reqwest 0.13 for Streamable HTTP, including SSE. It exposes a typed rmcp `Peer` to [`conformance`](../../src/conformance.rs); substituting HTTP method names is not a complete adapter. |
| Servers and fleet | [`dashboard`](../../src/dashboard.rs) and [`fixture`](../../src/fixture.rs) use axum 0.8, including WebSockets. [`flock`](../../src/flock.rs) and [`check_fleet`](../../src/check_fleet.rs) use tonic 0.14/prost. These are not replaced by an HTTP client. |
| Process lifecycle | [`bird`](../../src/bird.rs) and the CLI coordinate child processes, signals, cancellation and drain. No child may outlive its supervisor because a runtime stopped early. |
| Process telemetry | [`telemetry`](../../src/telemetry.rs) owns the existing facade; optional OpenTelemetry 0.33.1 uses blocking reqwest export. Tests also depend on Tokio. Default, optional and development dependency graphs all matter. |

### Upstream evidence and limits

The following primary documentation was inspected on 2026-12-04. Version
families below are those referenced by the upstream READMEs, not a new
lockfile or a claim that integration has been verified:

- [Arty 0.7](https://github.com/microsoft/oxidizer/blob/main/crates/arty/README.md)
  keeps each task on one worker for its lifetime, supports explicit worker
  policies, and cancels pending async tasks on shutdown. Its default monitor
  policy enables a local Seismograph connection outside test environments;
  event recording is a separate setting.
- [arty_tokio 0.3](https://github.com/microsoft/oxidizer/blob/main/crates/arty_tokio/README.md)
  enters a Tokio runtime on Arty workers; Tokio tasks still run on Tokio
  workers. It is explicitly **not permitted** for this migration.
- [anyspawn 0.12](https://github.com/microsoft/oxidizer/blob/main/crates/anyspawn/README.md)
  offers optional Arty/Tokio constructors and explicit join errors. It is
  useful only where a genuinely shared spawning boundary exists.
- [Fetch 0.22](https://github.com/microsoft/oxidizer/blob/main/crates/fetch/README.md)
  has a runtime-independent pipeline, but its bundled transport uses
  Tokio/hyper. Its default retries, circuit breaker and telemetry are
  inappropriate defaults for a workload measurement path. It is neither an
  MCP SDK nor a gRPC server replacement.
- [Arty's I/O extension](https://github.com/microsoft/oxidizer/blob/main/crates/arty/src/io/mod.rs)
  exposes `IoContext`/`Driver` integration infrastructure. The
  [I/O example](https://github.com/microsoft/oxidizer/blob/main/crates/arty/examples/arty_io.rs)
  initializes a no-op driver, not a native TCP transport.
  [bytesbuf_io](https://github.com/microsoft/oxidizer/blob/main/crates/bytesbuf_io/README.md)
  supplies asynchronous read/write abstractions, not sockets.
- [Fetch's custom transport entry point](https://github.com/microsoft/oxidizer/blob/main/crates/fetch/src/custom.rs)
  accepts a runtime-independent `RequestHandler` through `create_builder`.
  The handler owns actual network I/O and TLS; a custom clock and safe
  pipeline do not supply those implementations automatically.
- The [upstream rmcp manifest](https://github.com/modelcontextprotocol/rust-sdk/blob/main/crates/rmcp/Cargo.toml)
  declares unconditional `tokio` and `tokio-util` dependencies. Turning off
  defaults or replacing its reqwest transport alone cannot eliminate
  transitive Tokio.

Native, parity-complete replacements for all current MCP, gRPC and server
paths have **not** been established by this investigation. They are required
engineering work, not permission to stop at a bridge. Routerama is
route lookup, and rest_over_grpc transcodes tonic; neither establishes a
complete replacement for axum/tonic. These modules are not evidence of an
already available pure-Arty stack.

## Proposal and alternatives

Replace application/workload scheduling with Oxidizer's Arty and implement
native or runtime-independent networking and protocol adapters so that
Starling has **zero direct or transitive Tokio dependencies**, including
optional features, build tooling and tests, without dropping behavior.

**No compatibility bridge is allowed, even temporarily as an implementation
strategy:** no `arty_tokio`, second Tokio runtime, nested Tokio driver,
feature-gated legacy backend or hidden Tokio fallback. A bridge-only change
does not satisfy the request and must not be dispatched or merged as one.
Existing baseline Tokio code is replaced by the cutover, not hosted inside
Arty. Feasibility work precedes that cutover and continues into implementation.

### Dependency elimination matrix

The runtime worker owns every row, including feasibility, replacement,
cross-module call sites and tests. A reduction in direct imports alone is
not completion.

| Existing dependency or boundary | Required Tokio-free replacement | Evidence before cutover |
|---|---|---|
| `tokio`, `tokio-stream`, `tokio-util`; bootstrap, runner, channels, cancellation, timers and task joining | Arty-owned scheduling/time plus narrowly selected runtime-independent synchronization/stream primitives; Arty-only anyspawn if justified. | Configured worker placement, deadlines, one call per virtual user, panic/join/cancellation handling and complete drain. |
| Socket, DNS, signal and child-process facilities | Established public portable I/O/process crates polled by Arty; bounded reactor/blocking support is allowed, another application executor or Tokio is not. | Actual TCP and TLS client/server operations, process cleanup and signal handling on the supported Linux/macOS paths. |
| `rmcp`, including typed models, lifecycle, client and fixture server | A runtime-independent published SDK if one meets the contract; otherwise implement a tested typed protocol layer in Starling over mature transport/parsing crates. An upstream runtime-agnostic change is usable only once available on crates.io. | All current MCP revisions, lifecycle modes, session headers, bounded HTTP/SSE streaming, cancellation/close, catalog typing and existing conformance evidence. Update `Session` and all `Peer` consumers together. |
| `reqwest`, Fetch's bundled Tokio/hyper transport | Fetch custom `RequestHandler` over native/runtime-independent HTTP and TLS, with a non-Tokio clock and explicitly minimal pipeline. | No retries, redirects, proxy inheritance, circuit breaker, caching or payload telemetry; bounded streaming, deadlines and HTTPS trust parity. |
| `axum`, dashboard/fixture HTTP and WebSockets | Runtime-independent HTTP server/router and WebSocket implementation on the same portable I/O substrate. | Existing routes, local browser controls, fixture features, live frames, reconnect and offline report behavior. Routerama alone is insufficient. |
| `tonic`, `tonic-prost`, related service generation and any Tokio-coupled HTTP/2 stack | Runtime-independent HTTP/2/gRPC client/server adapters; retain `prost`/`protox` where Tokio-free and generate or implement typed service bindings without tonic runtime coupling. | Unchanged `flock.proto` wire messages, service/method paths, protobuf framing, gRPC status/trailers, HTTP/2 flow control and fleet TLS/mTLS interoperability. No REST substitution. |
| Optional OTLP SDK/exporter and blocking reqwest transport | Retain Tokio-free SDK components and use a supported custom native HTTP exporter client; replace coupled exporter pieces if necessary. | Existing logs/metrics/traces decoded against the allowlist, opt-in and shutdown/error behavior with `otlp` enabled. |
| Dev/build dependencies, test macros, fixture servers and HTTP clients | Arty or ordinary synchronous test drivers with the same native transport; remove Tokio-based test clients and build helpers too. | Default/all-feature/all-target dependency audits and meaningful protocol/lifecycle tests without ignored tests or coverage exclusions. |

### Stage 1: engineer and prove the native path

Start with published, maintained, runtime-independent building blocks rather
than writing socket/TLS implementations: evaluate
[`async-io`](https://github.com/smol-rs/async-io) /
[`async-net`](https://github.com/smol-rs/async-net) for readiness-backed
networking and [`futures-rustls`](https://github.com/rustls/futures-rustls)
with rustls for TLS over futures I/O. Arty remains the application executor;
do not introduce the smol executor just because its I/O crates are used.
Audit reactor wakeups, cancellation, thread lifetime and shutdown under Arty.

Select a public runtime-independent HTTP/2 engine and test its adapter before
replacing tonic. [WTX's manifest](https://github.com/c410-f3r/wtx/blob/main/wtx/Cargo.toml)
provides a concrete candidate with separate HTTP/2/gRPC and optional Tokio
features, not proof of interoperability or a preapproved dependency. Verify
the published version's feature graph, maintenance, licensing, stream
adapter and TLS/mTLS support. Prefer mature protocol engines; if a candidate
fails, select and implement another supported public path, not a Tokio
fallback. HTTP/1, SSE and WebSocket replacements need the same scrutiny.

Implement a vertical slice: an Arty task performs real fixture HTTP/SSE and
HTTPS traffic through the custom Fetch transport, and two independent
processes exchange existing protobuf RPCs over HTTP/2 with mutual TLS.
Use bounded buffers, cancellation and deadlines from the start. In the same
stage, implement and test the typed MCP replacement or a demonstrably
Tokio-free published SDK; merely replacing reqwest under rmcp cannot pass.

This feasibility gate is implementation sequencing, **not an approval
blocker or a spike-only deliverable**. The worker must carry the working
adapters into the full migration, resolve failed candidates and report exact
engineering blockers honestly. A no-op I/O driver, canned response or
dependency inventory is not a functioning transport. Do not claim Oxidizer
already supplies native TCP/HTTP/gRPC.

### Stage 2: complete the application and protocol cutover

1. Construct one application-owned Arty runtime and schedule orchestration
   and virtual-user tasks on it. Replace runtime-coupled primitives and all
   network/process call sites using the proven adapters, propagating errors
   through the existing outcome taxonomy. No macro-only adoption.
2. Preserve `load.threads` as the workload worker count with an explicit Arty
   worker policy. Distribute virtual users across those workers; task
   affinity must not serialize them all onto one worker. Preserve one
   in-flight request per virtual user, pacing, setup/request deadlines,
   drain limits and final accounting. No per-call runtime/client churn,
   blocking calls or nested runtime `block_on` on Arty workers.
3. Keep the internal MCP interface typed while replacing rmcp's `Peer`.
   Preserve exact-version negotiation/refusal, HTTP/SSE streaming,
   cancellation/close, session headers, request concurrency and bounded
   JSON/SSE/error responses. Preserve every currently supported revision and
   its conformance semantics. No silent version/protocol fallback. Protocol
   replacement is in scope, but untested hand-written JSON loops or
   incomplete HTTP/2/gRPC shortcuts are not substitutes for parity.
4. Configure Fetch through its custom transport only, never its bundled
   Tokio transport. Explicitly disable retries, hedges, redirects, ambient
   proxies, caching, circuit breaker, payload logging and automatic
   dependency telemetry in both pipeline and transport. Supply TLS
   verification and bounded response/SSE handling, including failures and
   stalled streams. Setup/discovery stay outside measured requests.
5. Explicitly disable Arty's monitor policy in production as well as tests.
   No Seismograph discovery socket, event recording or export by default.
   A future diagnostic opt-in needs separate review against
   [ADR-0005](0005-process-telemetry.md).
6. Join/drain tasks and sessions, stop/reap children and shut down telemetry
   before stopping the runtime and I/O substrate. Consider anyspawn only for
   a genuinely reusable Arty spawning boundary with explicit join errors.
   Consider `observed`, `tick`, `ohno` and `layered` individually; preserve
   the telemetry facade, error taxonomy, HDR measurement and public schemas
   rather than performing unrelated rewrites.

### Stage 3: prove zero Tokio and preserved behavior

Record before/after inverse dependency trees and resolved versions/features.
During implementation, every residual dependency is unfinished work with an
owner and removal action, not an accepted exception:

```sh
cargo tree --locked -i tokio
cargo tree --locked --all-features -i tokio
cargo tree --locked --all-features -e normal,build,dev -i tokio
cargo tree --locked --all-features --target all -e normal,build,dev -i tokio
```

If multiple Tokio versions make an inverse query ambiguous, query every
resolved version explicitly; a command failure is not proof of absence.
Use forward trees/locked metadata to establish absence when inverse queries
have no matching package. Inventory direct `tokio`, `tokio-stream` and
`tokio-util` use and every transitive path, including tests and build
generation. The final lockfile and relevant dependency graphs must contain
no Tokio packages, and no direct Tokio call sites may remain. Keep
Tokio-coupled libraries out of dev dependencies too. Do not say **fully
Tokio-free** before the zero-dependency and behavioral gates pass.

Use crates.io dependencies only, commit the existing Cargo/npm lockfiles
when changed, and preserve the pinned toolchain. No private, Git or local
path dependency, vendored protocol fork, toolchain downgrade, hidden feature
or disabled capability may disguise an unsupported path. Selecting a
dependency's genuinely independent native feature set is appropriate;
leaving a Starling feature that re-enables Tokio is not. Preserve MCP
revisions, HTTP/SSE, HTTPS, fleet mutual TLS, WebSockets, fixture
capabilities, conformance, OTLP and subprocess cleanup. No production
bridge migration is permitted at any stage.

### Safe public examples are a parallel deliverable

Author new examples from scratch using only synthetic inputs and the built-in
fixture. Do not read, copy, rename, force-add or publish ignored local
workloads. Keep the existing public `local.yaml` and `local.toml`; add only
explicitly reviewed per-file exceptions for new fixture workloads and an
`examples/README.md`. Never allowlist the whole examples directory.

Beginner instructions must use real installed CLI commands, low bounded
load/duration and public labels, with no keys, real-service targets or private
paths. Validate must remain network-free. Keep generated reports and run
results ignored, even when their inputs are synthetic. Explain fixture
startup, validation, a finite run and where ignored results go; a fresh user
must not need a private workload or knowledge of future spec commands.

Keep the opt-in contributor hook consistent with the exact public file
allowlist. Test both a permitted example and rejection of an unsafe local
path, without reading any actual private file. Share the reviewed inputs and
instructions, not captured workload results.

### Bounded worker ownership and merge order

The following two assignments can proceed on separate branches from this
ADR commit. This table prepares dispatch; it does not assert workers were
launched or their work was accepted.

| Worker | Exclusive ownership | Required result and boundary |
|---|---|---|
| Runtime (`feature/oxidizer-runtime`) | Runtime/bootstrap/runner/MCP and related `src` Rust modules, native transport/protocol adapters and cross-module call sites; existing Rust CLI tests except the examples registration below; **`Cargo.toml` and `Cargo.lock` exclusively**; `build.rs` only if strictly necessary; **`developer.md` exclusively**; `changelog.d/oxidizer-runtime.changed.md` if behavior is user-visible. | Own stages 1–3: engineer and test native network/TLS/HTTP/2 and typed MCP replacements first, then complete Arty-owned scheduling and all protocol/SDK/server/test/exporter replacements, disable monitor defaults and prove zero Tokio. No compatibility bridge; do not stop with a spike. Do not edit the examples worker's files. |
| Examples (`docs/safe-public-examples`) | Explicit new synthetic fixture example files; `examples/README.md`; root `README.md`, `QUICKSTART.md`, `CONTRIBUTING.md` as needed; `.gitignore`, `.pre-commit-config.yaml`, `tests/contributor_hooks.py`; new `tests/cli/examples.rs`, plus only its one-line module registration in `tests/cli.rs` if needed; its own changelog fragment. | Publish safe bounded starter scenarios and instructions; validate tracked public examples and exercise once/asserted execution against the fixture. Prove an unsafe synthetic local path stays ignored and is rejected by the hook. No Cargo manifests, `src`, `developer.md` or ADR/index edits. |

Merge the runtime change first only after zero-Tokio and parity gates, not
after a bridge or feasibility-only commit. Rebase the examples
change onto that result, resolve the CLI-test registration at its assigned
boundary, and run combined integration gates before merging examples.
Runtime documentation owns migration limitations; beginner documentation
must not claim capabilities beyond the integrated binary. No implementation
worker may expand ownership by editing the other's files without coordination.

### Alternatives

- **Stay on Tokio:** the credible lower-effort alternative preserves mature
  networking, tooling and the existing concurrency model. It is not selected
  because the user explicitly requires zero Tokio. This records the cost
  trade-off, not permission to substitute a partial migration.
- **Arty with arty_tokio or another compatibility bridge:** explicitly
  rejected by the user, including temporary, hidden and feature-gated forms.
  It preserves the dependency being removed and is not the implementation.
- **Macro-only adoption:** rejected because it can leave all meaningful
  scheduling on Tokio and does not satisfy runtime ownership or removal.
- **Untested total rewrite:** replacing SDKs/protocol adapters is authorized,
  but a cutover before native MCP/gRPC/server evidence is rejected. Dropping
  streaming, TLS, telemetry or cleanup is not compatibility.
- **Permanent selectable backends:** rejected for this migration. Use
  focused reversible commits, not an indefinite dual-runtime product
  selector and duplicated protocol implementations.

## Consequences and verification

Thread-affine scheduling changes task placement, and replacing SDK/server
layers adds protocol maintenance and interoperability costs. Reactor
integration can expose starvation, timing, cancellation and shutdown bugs.
Failed native-path tests require engineering corrections before cutover,
not compatibility exceptions. Revisit the design if measured behavior
contradicts its assumptions; any change to the zero-Tokio requirement must
be explicit rather than silently relaxing it. There is no speed,
resource-use or reliability improvement claim yet; comparable fixture
measurements must precede any such claim.

Preserve CLI/config/report/protobuf contracts and existing exit statuses.
Keep [ADR-0002](0002-telemetry-is-not-dispatch.md)'s heartbeat observational:
runtime workers are not permission to dispatch workloads through telemetry.
Preserve histogram aggregation and setup exclusion from
[ADR-0003](0003-percentiles-need-distributions.md), the result privacy boundary
in [ADR-0004](0004-keep-payloads-out-of-results.md), and ADR-0005's default
stderr schema, nonblocking request measurement, explicit OTLP opt-in,
field allowlist and exporter shutdown. Dependency events must not bypass the
facade. Preserve `init`/`validate` without exporters or target traffic.

Implementation verification must record exact commands and actual outcomes:

1. Build the frontend **before Rust**, with existing locks:
   `npm --prefix web ci`, then `npm --prefix web run build`.
   Start with focused runner/lifecycle/MCP tests and the existing protocol,
   conformance and telemetry suites. Include task placement across configured
   workers, one request per virtual user, deadlines, cancellation, final drain,
   join failure and child cleanup. For example safety, run the new
   `cargo test --locked --test cli examples::` tests and
   `python3 tests/contributor_hooks.py`. The new selector is a planned test,
   not an existing test or a reported pass.
2. On integration run the [documented checks](../../developer.md#test-changes):
   `cargo fmt --all -- --check`,
   `cargo clippy --locked --workspace --all-targets --all-features -- -D warnings`,
   `cargo test --locked --workspace --all-features` and
   `cargo build --locked --release`. Capture the dependency inventory above.
   Preserve the measured coverage baseline without exclusions or weakened
   checks. [PR #9](https://github.com/monk-eee/starling/pull/9)'s coverage work
   is independent; do not describe its proposed floor as already on `main`.
3. Install from the integrated checkout and perform the
   [out-of-checkout CLI smoke test](../../QUICKSTART.md#verify-the-install-and-read-the-logs).
   Confirm report creation, positive successful request counts, default
   lifecycle JSON on stderr, no implicit network export, no additional
   runtime discovery/monitor socket and no leftover children after shutdown.
   Check binary metadata as well as text for private build/authoring paths.
4. Run `cargo test --locked --all-features --test cli telemetry::`.
   Decode default stderr and optional OTLP signals against the existing
   allowlist, including failure and shutdown. Tests disabling monitors by
   default do not prove the production monitor policy is disabled.
5. Exercise the [Linux container path](../../developer.md#verify-two-linux-containers):
   `docker build --build-arg STARLING_FEATURES=otlp -t starling .`,
   `docker pull node:22-bookworm-slim`, then
   `python3 tests/flock_containers.py starling node:22-bookworm-slim`.
   Preserve fleet mTLS admission/rejection, HTTPS protocol checks, certificate
   failures and stale/rejoin behavior. Build the debug binary and run the
   documented browser suite (`npm run test:e2e` from `web`) for local controls,
   WebSocket disconnection/reconnection and offline reports. Run the macOS
   lifecycle/installed CLI path via CI if unavailable locally; report pending
   or unavailable checks, never invented platform passes.
6. Review only the intended staged files, exact example allowlist, ignored
   output paths, and every outgoing commit's author/committer/trailers before
   publication. Use a public noreply identity, command-scoped if needed;
   do not change another contributor's Git configuration. Keep private
   workload inputs, full target paths, responses, keys and generated reports
   out of published changes and verification attachments.

Keep native adapters, protocol replacement, scheduling and examples in focused,
reversible commits. If parity fails, revert the affected change and rerun its
gates; do not leave a permanent backend selector as the rollback mechanism.
Proposal-only documentation needs local-link and diff checks, not a fabricated
build, benchmark or changelog entry. All implementation gates above are
requirements, **not results recorded by this ADR**.

## Decision history

Proposed 2026-12-04. Acceptance, deciding maintainer and public review reference
are not recorded. Creating branches, dispatching implementation work or
passing verification does not accept this record. This proposal does not
supersede or imply acceptance of the earlier proposed ADRs.
