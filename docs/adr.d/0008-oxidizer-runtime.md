# ADR-0008: Replace Tokio with Oxidizer and native transports

**Status:** Accepted · **Proposed:** 2026-12-04 · **Accepted:** 2026-12-08 by monk-eee ([#34](https://github.com/monk-eee/starling/pull/34))

## Context and scope

The requested direction is to replace Tokio and related infrastructure with
[Microsoft Oxidizer](https://github.com/microsoft/oxidizer), while retaining a
usable, shareable way to get started. Oxidizer is a collection of crates, not
a drop-in replacement for every component of Starling's network stack.
The user requires a fully Tokio-free implementation and explicitly rejects
compatibility bridges. This record defined that implementation target and
its verification before the migration, which landed in
[#14](https://github.com/monk-eee/starling/pull/14); it does not record
benchmark results or a release. The amended design deliberately
changes the internal flock wire transport; it preserves public workload,
report and MCP contracts, not cross-version gRPC interoperability.

The baseline is `main` at `e412315bbfaf8ed35c18267879d20f2c2cc1c569`.
The [developer guide](../../developer.md) and
[public fixture workload](../../examples/local.yaml) describe current
behavior; future interfaces in the specification are not migration inputs.
At that baseline, the [manifest](../../Cargo.toml) declared:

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
- [hyper 1.10.1's published dependencies](https://crates.io/api/v1/crates/hyper/1.10.1/dependencies)
  include an unconditional normal `tokio` dependency. Supplying custom I/O
  or disabling hyper's defaults therefore does not meet the zero-Tokio gate.

The crate-selection checks below do not establish tested MCP/server
replacements or a completed migration. Routerama is route lookup, and
rest_over_grpc transcodes tonic; neither supplies a complete native network
stack. Instead of adopting another HTTP/2/gRPC engine such as `wtx`, remove
that internal transport requirement as described below. Oxidizer's extension
points still require real TCP, TLS and HTTP adapters.

## Proposal and alternatives

Replace application/workload scheduling with Oxidizer's Arty and implement
native or runtime-independent networking and protocol adapters so that
Starling has **zero direct or transitive Tokio dependencies**, including
optional features, build tooling and tests. Preserve behavior and data
boundaries except for the explicitly changed internal flock wire transport.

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
| `tokio`, `tokio-stream`, `tokio-util`; bootstrap, runner, channels, cancellation, timers and task joining | Pure `arty` runtime with `tick` and `performables`, using only Tokio-free features; Arty-only anyspawn only if justified. | Configured worker placement, deadlines, one call per virtual user, panic/join/cancellation handling and complete drain. |
| Socket, DNS, signal and child-process facilities | `async-net`/`async-io`, `async-process`, and `async-signal`/`ctrlc` polled by Arty; bounded reactor/blocking support is allowed, another application executor or Tokio is not. | Actual TCP and TLS client/server operations, process cleanup and signal handling on the supported Linux/macOS paths. |
| `rmcp`, including typed models, lifecycle, client and fixture server | Typed JSON-RPC 2.0 plus Streamable HTTP/SSE in `src/mcp.rs` and `src/fixture.rs`, over the native HTTP/TLS stack. | All four MCP revisions, lifecycle modes, session headers, bounded HTTP/SSE streaming, cancellation/close, catalog typing and existing conformance evidence. Update `Session` and all `Peer` consumers together. |
| `reqwest`, Fetch's bundled transport, hyper | Fetch custom `RequestHandler` over HTTP/1.1 and `futures-rustls`/`rustls`, with a non-Tokio clock and explicitly minimal pipeline; no hyper. | No retries, redirects, proxy inheritance, circuit breaker, caching or payload telemetry; bounded streaming, deadlines and HTTPS trust parity. |
| `axum`, dashboard/fixture HTTP and WebSockets | `httparse` + `http` for bounded HTTP/1.1 handling and `async-tungstenite` with defaults disabled, over the same portable I/O substrate. | Existing routes, local browser controls, fixture features, live frames, reconnect and offline report behavior. Routerama alone is insufficient. |
| `tonic`, `tonic-prost`, `tonic-prost-build` and HTTP/2/gRPC | Protobuf over HTTP/1.1 for the two internal unary calls, with the same mTLS policy. Compile unchanged `proto/flock.proto` messages through `prost-build` + `protox`; no `wtx` or gRPC engine. | Exact POST routes/content type below, protobuf message parity, bounded HTTP error handling, roster/collector semantics and mTLS admission/rejection. Mixed old/new binaries are intentionally not wire-compatible. |
| Optional OTLP SDK/exporter and blocking reqwest transport | `opentelemetry`, `opentelemetry_sdk`, `opentelemetry-otlp` with defaults disabled and a `ureq` custom HTTP client; no Tokio/reqwest/hyper transport features. | Existing logs/metrics/traces decoded against the allowlist, opt-in, nonblocking measurement and shutdown/error behavior with `otlp` enabled. |
| Dev/build dependencies, test macros, fixture servers and HTTP clients | Arty or ordinary synchronous test drivers with the same native transport; remove Tokio-based test clients and build helpers too. | Default/all-feature/all-target dependency audits and meaningful protocol/lifecycle tests without ignored tests or coverage exclusions. |

### Selected published crate stack

The 2026-12-04 crates.io selection check identifies the following standard
crates and Tokio-free feature choices. This is dependency-selection
evidence, not a result from Starling's final lockfile or tested adapters:

- **Runtime/time/sync:** [`arty`](https://crates.io/crates/arty),
  [`tick`](https://crates.io/crates/tick) and
  [`performables`](https://crates.io/crates/performables), with Arty monitoring
  disabled by default and no Tokio clock or spawning backend.
- **TCP/processes/signals:** [`async-net`](https://crates.io/crates/async-net)
  with readiness supplied by [`async-io`](https://crates.io/crates/async-io),
  [`async-process`](https://crates.io/crates/async-process), and
  [`async-signal`](https://crates.io/crates/async-signal) /
  [`ctrlc`](https://crates.io/crates/ctrlc). Arty polls application futures;
  no smol/async-std executor is introduced.
- **TLS/mTLS:** [`futures-rustls`](https://crates.io/crates/futures-rustls)
  plus [`rustls`](https://crates.io/crates/rustls), preserving server-name,
  CA and client-certificate verification.
- **HTTP/1.1 client/server:** [`httparse`](https://crates.io/crates/httparse)
  + [`http`](https://crates.io/crates/http), behind bounded, tested adapters,
  with Oxidizer Fetch's `custom::create_builder` for the client pipeline.
  `async-h1` is a possible Tokio-free HTTP alternative, but its
  [2.3.4 dependency manifest](https://crates.io/api/v1/crates/async-h1/2.3.4/dependencies)
  includes `async-global-executor`; it is not selected for this pure-Arty
  design. Do not trade a Tokio bridge for another application executor.
- **WebSockets:** [`async-tungstenite`](https://crates.io/crates/async-tungstenite)
  with `default-features = false`, adapted to the same I/O/TLS streams without
  enabling its Tokio or other runtime backends.
- **Optional OTLP:** [`opentelemetry`](https://crates.io/crates/opentelemetry),
  [`opentelemetry_sdk`](https://crates.io/crates/opentelemetry_sdk) and
  [`opentelemetry-otlp`](https://crates.io/crates/opentelemetry-otlp), each
  with `default-features = false`, plus
  [`ureq`](https://crates.io/crates/ureq) as a custom HTTP client. Keep logs,
  metrics and traces behind the existing `otlp` feature. Blocking export
  stays off the request-measurement path and Arty workers, with bounded
  support-thread lifetime and provider shutdown; it is not another async
  runtime.
- **MCP:** typed JSON-RPC 2.0 and Streamable HTTP/SSE handling for Starling's
  exact methods, fixture capabilities and conformance rules across
  `2025-03-26`, `2025-06-18`, `2025-11-25` and `2026-07-28`.
  Remove rmcp rather than retain its unconditional Tokio dependency.
- **Internal message generation:** [`prost-build`](https://crates.io/crates/prost-build)
  + [`protox`](https://crates.io/crates/protox), retaining
  [`prost`](https://crates.io/crates/prost) messages without tonic service
  bindings or a system `protoc` dependency.

Use Fetch's minimal dispatch pipeline: no retries, circuit breaker, hedging,
redirects, proxy inheritance or payload/dependency telemetry. Neither Fetch's
bundled transport nor hyper 1.10.1 meets the zero-Tokio constraint. HTTP/2
and `wtx` are no longer needed for Starling's internal calls.

### Internal flock transport: Protobuf over HTTP/1.1

Replace only Starling's two internal Starling-to-Starling unary RPC
transports. Keep the service/message declarations and field numbers in
[`proto/flock.proto`](../../proto/flock.proto), compiling messages with
`prost-build` + `protox`, without `tonic`, `tonic-prost`,
`tonic-prost-build` or `wtx`:

| HTTP/1.1 request | Protobuf request | Protobuf response |
|---|---|---|
| `POST /starling.flock.v1.Telemetry/CheckIn` | `Heartbeat` | `Receipt` |
| `POST /starling.flock.v1.CheckCollector/Submit` | `CheckSubmission` | `Receipt` |

Use `content-type: application/x-protobuf` for requests and successful
responses, with one raw protobuf message in the body, not a gRPC envelope
or JSON replacement. An empty encoded `Receipt` is valid. Bound headers,
bodies, connection lifetime and deadlines; reject malformed messages,
unsupported methods/content types and unknown routes. Define and test HTTP
status-to-existing-error mapping without exposing payloads or error chains.
No gRPC trailers, HTTP/2 framing or HTTP/2 engine is retained.

Preserve the exact trust configuration: `STARLING_FLOCK_CA`,
`STARLING_FLOCK_CERT` and `STARLING_FLOCK_KEY`. Numeric loopback may use
plaintext HTTP; non-loopback fleet communication still requires HTTPS with
mutual TLS. Do not relax CA, hostname or client-certificate checks, broaden
plaintext admission or send flock credentials to MCP targets or exporters.
Keep roster identity/incarnation/sequence handling, duplicate/stale/rejoin
rules, heartbeat retry/drain behavior and finite collector campaign,
worker-ID, revision/schema and idempotent-submission checks unchanged.
Transport-level automatic retries remain disabled; existing application
heartbeat retry policy is not a workload-request retry.

**Trade-off:** this changes the internal bird-to-controller and
worker-to-collector wire transport. Old gRPC birds/controllers and the new
HTTP/1.1 binaries are **not wire-compatible across the cutover**. Upgrade
each communicating fleet together; do not introduce a dual-protocol
listener or compatibility fallback. In exchange, Starling eliminates
HTTP/2/gRPC engine integration and maintenance completely. Protobuf data
schemas, mTLS security and observational/result-only semantics remain.
This is not a change to the external MCP protocol.

### Stage 1: engineer and prove the native path

Implement a vertical slice: Arty tasks perform real fixture HTTP/SSE and
HTTPS traffic through Fetch's custom transport, and two independent
processes exchange `Heartbeat`/`CheckSubmission` messages through the exact
HTTP/1.1 POST routes with mutual TLS. Compile the existing protobuf through
`prost-build` + `protox` and test HTTP success/error handling, including the
empty `Receipt`, independently of the old gRPC transport. Test loopback
plaintext, non-loopback mTLS enforcement and invalid CA/name/client identity.

Implement the typed MCP client and fixture for all four revisions and
their conformance rules in this stage. Merely replacing reqwest under rmcp
cannot pass. Audit reactor wakeups, cancellation, bounded buffers, deadlines,
thread lifetime and shutdown while Arty remains the only application runtime.

This feasibility gate is implementation sequencing, **not an approval
blocker or a spike-only deliverable**. The worker must carry the working
adapters into the full migration, resolve failed candidates and report exact
engineering blockers honestly. A no-op I/O driver, canned response or
dependency inventory is not a functioning transport. Do not claim Oxidizer
already supplies native TCP/HTTP; this design no longer requires gRPC.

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
   incomplete SSE/lifecycle handling are not substitutes for parity.
4. Configure Fetch through its custom transport only, never its bundled
   Tokio transport. Explicitly disable retries, hedges, redirects, ambient
   proxies, caching, circuit breaker, payload logging and automatic
   dependency telemetry in both pipeline and transport. Supply TLS
   verification and bounded response/SSE handling, including failures and
   stalled streams. Setup/discovery stay outside measured requests.
5. Cut over both internal endpoints to the HTTP/1.1 protobuf contract above
   and replace tonic generation with `prost-build` + `protox`. Remove all
   tonic/HTTP/2/gRPC/`wtx` dependencies, not just imports. Preserve mTLS,
   roster and collector semantics; document the coordinated binary upgrade
   and intentional internal wire incompatibility in the implementation
   guide/changelog. Do not keep a legacy backend behind a feature.
6. Explicitly disable Arty's monitor policy in production as well as tests.
   No Seismograph discovery socket, event recording or export by default.
   A future diagnostic opt-in needs separate review against
   [ADR-0005](0005-process-telemetry.md).
7. Join/drain tasks and sessions, stop/reap children and shut down telemetry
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
Also verify that tonic service generators, hyper, `wtx` and HTTP/2/gRPC
engines were eliminated rather than moved into build/dev or optional paths.
Exercise the new HTTP/1.1 fleet wire contract and unchanged mTLS/admission
semantics; do not require or claim old/new gRPC interoperability.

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
| Runtime (`feature/oxidizer-runtime`) | Runtime/bootstrap/runner/MCP and related `src` Rust modules, native transport/protocol adapters and cross-module call sites; existing Rust CLI tests except the examples registration below; **`Cargo.toml` and `Cargo.lock` exclusively**; `build.rs` for `prost-build` + `protox` generation; **`developer.md` exclusively**; runtime-specific `tests/flock_containers.py` updates preserving its verification; `changelog.d/oxidizer-runtime.changed.md` for the wire cutover. | Own stages 1–3: engineer and test native network/TLS, internal HTTP/1.1 protobuf endpoints and typed MCP replacements first, then complete pure-Arty scheduling and all protocol/SDK/server/test/exporter replacements, disable monitor defaults and prove zero Tokio. Document the fleet wire break. No compatibility bridge; do not stop with a spike. Do not edit the examples worker's files. |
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
  but a cutover before native MCP/HTTP/TLS evidence is rejected. Dropping
  streaming, TLS, telemetry or cleanup is not compatibility.
- **Preserve gRPC with a new HTTP/2 engine:** rejected for the two internal
  unary endpoints. It adds HTTP/2/gRPC adapter and engine maintenance with
  no external interoperability requirement to justify it. Protobuf over
  HTTP/1.1 preserves message/security/collector semantics with less machinery,
  at the explicit cost of a coordinated, wire-incompatible fleet cutover.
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

Preserve CLI/config/report/protobuf message contracts and existing exit
statuses, while deliberately changing the internal fleet transport and
requiring coordinated upgrades as described above.
Keep [ADR-0002](0002-telemetry-is-not-dispatch.md)'s heartbeat observational:
runtime workers are not permission to dispatch workloads through telemetry.
Preserve histogram aggregation and setup exclusion from
[ADR-0003](0003-percentiles-need-distributions.md), the result privacy boundary
in [ADR-0004](0004-keep-payloads-out-of-results.md), and ADR-0005's default
stderr schema, nonblocking request measurement, explicit OTLP opt-in,
field allowlist and exporter shutdown. Preserve
[ADR-0006](0006-versioned-conformance-evidence.md)'s stable rule IDs,
revision/suite/verdict evidence and separate finite result-only campaigns;
never turn the protobuf POSTs into dispatch. Dependency events must not
bypass the facade. Preserve `init`/`validate` without exporters or target
traffic.

Implementation verification must record exact commands and actual outcomes:

1. Build the frontend **before Rust**, with existing locks:
   `npm --prefix web ci`, then `npm --prefix web run build`.
   Start with focused runner/lifecycle/MCP tests and the existing protocol,
   conformance and telemetry suites. Include task placement across configured
   workers, one request per virtual user, deadlines, cancellation, final drain,
   join failure and child cleanup. For example safety, run the new
   `cargo test --locked --test cli examples::` tests and
   `python3 tests/contributor_hooks.py`. The selector was planned when this
   record was written; [#12](https://github.com/monk-eee/starling/pull/12)
   added it in [`tests/cli/examples.rs`](../../tests/cli/examples.rs).
2. On integration run the [documented checks](../../developer.md#test-changes):
   `cargo fmt --all -- --check`,
   `cargo clippy --locked --workspace --all-targets --all-features -- -D warnings`,
   `cargo test --locked --workspace --all-features` and
   `cargo build --locked --release`. Capture the dependency inventory above.
   Preserve the measured coverage baseline without exclusions or weakened
   checks. [PR #9](https://github.com/monk-eee/starling/pull/9) has since
   merged the 90% floors in [`tests/coverage.py`](../../tests/coverage.py);
   keep them.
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
   Preserve `tests/flock_containers.py` coverage while adapting its internal
   fleet calls to protobuf over HTTP/1.1: mTLS admission/rejection, HTTPS MCP
   revision checks, certificate failures, collector campaigns and stale/rejoin
   behavior. Add route/content-type/protobuf/error and non-loopback plaintext
   rejection cases; do not turn off security checks to accommodate the new
   transport. Build the debug binary and run the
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

Amended 2026-12-04 after the user selected the simplified pure-Arty design:
replace the earlier draft's HTTP/2/gRPC preservation and `wtx` candidate with
Protobuf over HTTP/1.1 + mTLS for the two internal endpoints. Record the
Tokio-free published-crate selections and intentional mixed-version wire
break without relaxing zero Tokio, no bridges or ADR-0002–0006 invariants.
Status remains Proposed; maintainer acceptance is not recorded.

Implemented 2026-12-04 in [#14](https://github.com/monk-eee/starling/pull/14)
(native Oxidizer/Arty runtime, zero Tokio in `Cargo.lock`), after the
proposal in [#10](https://github.com/monk-eee/starling/pull/10). The safe
public examples landed in [#12](https://github.com/monk-eee/starling/pull/12).

Accepted 2026-12-08 by maintainer monk-eee in
[#34](https://github.com/monk-eee/starling/pull/34).
