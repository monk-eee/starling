# Working on Starling

- Use the [developer guide](developer.md), [changelog](CHANGELOG.md) (`v0.7.0`),
  and [public workload example](examples/local.yaml) for current behavior. The
  [specification](docs/SPEC.md) also contains future interfaces; an example in
  the spec is not proof that a command exists.
- Check the [decision index](docs/adr.d/README.md) when changing telemetry,
  measurements, exported data, or runtime/transport boundaries. Distinguish a
  proposed ADR from acceptance: for example,
  [ADR-0008](docs/adr.d/0008-oxidizer-runtime.md),
  [ADR-0009](docs/adr.d/0009-crates-io-starling-flock.md) and
  [ADR-0010](docs/adr.d/0010-product-boundary-and-contracts.md) remain Proposed
  records until a maintainer accepts them, even where implementation has
  landed. Don't invent a decision-maker, release, or verification result.
- Build the frontend before compiling Rust. Use the existing Cargo and npm
  lockfiles. Prefer portable CLI examples and exercise the relevant macOS or
  Linux container path; report what actually ran.
- Keep first-party test coverage above the 90% gates in
  [tests/coverage.py](tests/coverage.py) (90% Rust executable lines; 90%
  dashboard lines and branches; see
  [measuring coverage](developer.md#measure-test-coverage)).
- Keep workload inputs, full target paths, raw results, keys and generated
  reports out of public changes. Use the built-in fixture for examples and
  tests. Don't register a whole new example directory as public just to make
  a local scenario compile.
- For bootstrap or logging changes, verify the [installed CLI smoke test](QUICKSTART.md#verify-the-install-and-read-the-logs)
  and the [process telemetry boundary](docs/adr.d/0005-process-telemetry.md).
  Check binary metadata and outgoing Git identities as well as text before publishing.
- For a user-visible change, update the relevant guide and add a
  [changelog fragment](changelog.d/README.md). The
  [pre-commit setup](CONTRIBUTING.md#optional-pre-commit-hook) is opt-in;
  don't change someone else's Git configuration. Multi-agent coordination
  defaults live in [.github/governor.json](.github/governor.json).
