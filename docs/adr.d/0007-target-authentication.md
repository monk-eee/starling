# ADR-0007: Scope authentication to the MCP target

**Status:** Accepted · **Proposed:** 2026-11-23 · **Accepted:** 2026-12-08 by monk-eee ([#34](https://github.com/monk-eee/starling/pull/34))

## Context and scope

[MCP sessions](../../src/mcp.rs) can use HTTP or HTTPS. HTTPS authenticates
the **server**; when this record was proposed, Starling did not authenticate
the **client** to an MCP target. The credentials for bird telemetry and for
optional OTLP export are for different peers and must not be reused.

## Proposal and alternatives

Keep anonymous targets simple. For a future authenticated target, let the
operator bind a credential reference to one exact HTTPS origin on the
machine making the request. Resolve the secret there, not in the controller
or a browser upload. Start with a bounded bearer-token use case; decide
separately whether OAuth acquisition/refresh or target mTLS is needed.
Do not send a credential over plaintext, follow redirects with it, or reuse
it for a different named endpoint. Missing or expired credentials must not
silently fall back to anonymous access.

Arbitrary headers or literal tokens in workload YAML would be easier to
implement but would turn ordinary scenarios, dashboard uploads and repro
commands into secret-bearing artifacts. A single global token would also
let an unrelated workload select its recipient.

## Consequences and verification

Before [#22](https://github.com/monk-eee/starling/pull/22), endpoints
requiring client credentials could not be tested directly. That change
implements a bearer token bound to one exact HTTPS origin through
[`target.auth` or `--bearer-env`/`--auth-origin`](../../developer.md#connect-across-machines);
OAuth acquisition/refresh and target mTLS remain separate decisions. The
[authentication tests](../../tests/cli/auth.rs) exercise two synthetic HTTPS
origins and check that only the intended one receives the credential. They
also verify that denied credentials fail the run and that no secret occurs in
diagnostics, live frames, reports or [OTLP](0005-process-telemetry.md). The
[report privacy boundary](0004-keep-payloads-out-of-results.md) still applies.

## Decision history

- 2026-11-23: Proposed in [#6](https://github.com/monk-eee/starling/pull/6).
- 2026-12-07: Implemented in [#22](https://github.com/monk-eee/starling/pull/22).
- 2026-12-08: Accepted by maintainer monk-eee in
  [#34](https://github.com/monk-eee/starling/pull/34).
