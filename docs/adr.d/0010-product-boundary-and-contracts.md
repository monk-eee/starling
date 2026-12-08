# ADR-0010: Separate workload performance contracts from official MCP conformance

**Status:** Accepted · **Proposed:** 2026-12-07 · **Accepted:** 2026-12-08 by monk-eee ([#34](https://github.com/monk-eee/starling/pull/34))

## Context and scope

Starling's documentation has described it variously as a load tester, a
conformance checker and a dashboard. The [specification](../SPEC.md) still
carried roadmap goals (stdio servers, a broad conformance suite, arbitrary
graphs) that pull in different directions. Without a stated boundary, each
new request can turn Starling into a second MCP conformance suite, an
observability platform or a workload programming language, and each of
those is a maintenance treadmill.

This record states the product thesis:

> **Starling proves that your MCP server stays correct when it's under
> realistic pressure.**

What already exists in `v0.6.0` (see the [README](../../README.md) and
[developer guide](../../developer.md)):

- A load engine for HTTP and HTTPS Streamable HTTP MCP targets on the
  Oxidizer Arty runtime ([ADR-0008](0008-oxidizer-runtime.md)).
- Per-case assertions on tool results
  ([example](../../examples/case-assertions.yaml)).
- A bounded, versioned `starling check` profile
  ([ADR-0006](0006-versioned-conformance-evidence.md)) covering lifecycle and
  first-page catalog checks.
- A live dashboard that reopens offline as an HTML report, plus JSON, YAML,
  CSV and JUnit outputs ([ADR-0004](0004-keep-payloads-out-of-results.md)).
- Optional OTLP/HTTP process telemetry
  ([ADR-0005](0005-process-telemetry.md)).
- A YAML `assert` gate with `error_rate`, `p95`, `p99` and `min_requests`
  ([performance-gate example](../../examples/performance-gate.yaml)).

What this record proposed is the boundary between those layers and the next
contracts to build. When proposed, none of the flags or files below existed;
see the decision history for what has since landed.

## Proposal and alternatives

**Decision:** Starling is a server-side HTTP/HTTPS MCP engineering tool for
the developer laptop → CI → pre-production performance qualification path.
It treats the official
[MCP Conformance Test Framework](https://github.com/modelcontextprotocol/conformance/blob/main/README.md)
as the upstream spec-compliance authority and invests in correctness under
load, performance contracts and regression evidence instead.

Each layer answers one question:

| Layer | Question it answers | Boundary |
|---|---|---|
| Official MCP Conformance Test Framework | *Is this implementation spec compliant?* | Upstream authority. Starling complements it (and may consume its results where practical); it does not chase full-spec parity. |
| Starling correctness assertions | *Did this workload behave correctly?* | Per-case checks on the operations the workload actually sends. `starling check` stays a bounded pre-load protocol smoke. |
| Starling load engine | *What happens under concurrency?* | Closed-model virtual users, sessions and timing against one selected endpoint. |
| Starling telemetry | *Why did it happen?* | Export OTLP and let existing tools visualize it. Do not rebuild Grafana or an observability platform. |
| Live dashboard | *What's happening right now?* | Answers six questions only (below). |
| Offline report and baseline comparison | *What changed, and can I prove it?* | Machine-readable artifacts alongside HTML, plus regression deltas against a baseline. |
| CI performance contracts | *Should this build ship?* | Exit 0 when every contract passes, exit 1 otherwise. |

The live dashboard is limited to these six questions:

1. How hard are we hitting it?
2. How fast does it respond?
3. How many requests are failing?
4. What kinds of failures are occurring?
5. Is MCP correctness degrading?
6. Where does the bottleneck appear?

A proposed panel that answers none of them belongs in exported telemetry or
an offline artifact, not the dashboard.

### Out of scope unless a separate ADR justifies it

- **Client-side MCP conformance.** Starling acts as a client against servers.
- **STDIO transport.** A launched child process per session is a
  fundamentally different workload model (process lifecycle, local resource
  contention) from a networked server under concurrent sessions.
- **Grafana-style features:** arbitrary dashboard builders, flame graphs and
  trace explorers.
- **Large workload DSLs.** Workloads must stay small enough to review by
  inspection; logic that needs a programming language belongs in the server
  under test or the caller's pipeline.

### Follow-up contracts tracked by this record

These were proposals when this record was written. Both have since been
implemented (see the decision history); the [developer guide](../../developer.md#compare-against-a-baseline)
describes current behavior:

1. **Expanded MCP performance contracts.** Add `throughput`,
   `initialize_success_rate`, `protocol_violations` and `tool_error_rate`
   to the existing `assert` rules, and a `--assert` CLI option so a pipeline
   can set or override contracts without editing the workload file. The
   exit-code contract stays: 0 when all pass, 1 when any fails, and an
   incomplete run never passes.
2. **Baseline comparison and regression detection.** Add `--baseline` to
   `run`, a `starling compare` command for two existing result directories,
   and a machine-readable `comparison.json` recording each metric's baseline,
   current value, delta and verdict. Comparisons use merged distributions,
   not averaged percentiles ([ADR-0003](0003-percentiles-need-distributions.md)),
   and must not copy payloads ([ADR-0004](0004-keep-payloads-out-of-results.md)).

### Alternatives considered

- **Grow `starling check` into a full conformance suite.** It would make a
  single tool answer every question, but duplicates upstream work and turns
  each MCP revision into Starling maintenance. Rejected; `check` stays a
  bounded smoke with versioned evidence.
- **Build a general observability UI.** It would avoid a second tool for
  diagnosis but competes with mature platforms that already consume OTLP.
  Rejected.
- **Support STDIO alongside HTTP.** It would reach local-only servers but
  needs a separate process-supervision model and its results are not
  comparable to networked load. Deferred to a separate ADR if demand appears.
- **Leave the boundary implicit.** Cheapest now, but every feature debate
  reopens the same question.

## Consequences and verification

Narrowing scope makes it easier to say no to features and to keep artifacts
stable enough for baseline comparison. The cost is that users wanting STDIO,
client conformance or deep trace exploration must use other tools.

Revisit this record if the official conformance framework stops covering
server-side Streamable HTTP, if most users of Starling need STDIO targets,
or if OTLP export proves insufficient to answer *why* without in-product
views.

Observations that would contradict it:

- A dashboard change that adds a panel answering none of the six questions.
- A `starling check` rule that duplicates an upstream conformance scenario
  without a load-specific reason.
- A workload schema change that requires control flow or user-defined
  functions to express a common scenario.
- The follow-up contracts can be tested by running the
  [performance-gate example](../../examples/performance-gate.yaml) against the
  fixture with a contract set to fail and confirming exit 1, and by comparing
  a run with itself and confirming `comparison.json` reports no regression.

## Decision history

- 2026-12-07: Proposed in [#24](https://github.com/monk-eee/starling/pull/24).
- 2026-12-07: Expanded performance contracts implemented in
  [#25](https://github.com/monk-eee/starling/pull/25). `--assert` landed as a
  switch that *requires* a workload contract before the run starts, rather
  than one that sets or overrides contracts from the command line.
- 2026-12-07: Baseline comparison, `starling compare` and `comparison.json`
  implemented in [#27](https://github.com/monk-eee/starling/pull/27).
- 2026-12-07 to 2026-12-08: The GitHub Action exposed contracts and baselines
  in [#26](https://github.com/monk-eee/starling/pull/26) and
  [#28](https://github.com/monk-eee/starling/pull/28). Official MCP
  conformance results are consumed in
  [#31](https://github.com/monk-eee/starling/pull/31) and
  [#32](https://github.com/monk-eee/starling/pull/32).
- 2026-12-08: Accepted by maintainer monk-eee in
  [#34](https://github.com/monk-eee/starling/pull/34).
