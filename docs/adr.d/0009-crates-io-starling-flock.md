# ADR-0009: Publish Starling to crates.io as `starling-flock`

**Status:** Accepted · **Proposed:** 2026-12-04 · **Accepted:** 2026-12-08 by monk-eee ([#34](https://github.com/monk-eee/starling/pull/34))

## Context and scope

Today, installing Starling natively requires cloning the repository,
installing Node.js 22.12+ with npm, building the embedded React dashboard,
and running `cargo install --path . --locked`
([`QUICKSTART.md`](../../QUICKSTART.md#install-the-cli)). The package
[manifest](../../Cargo.toml) sets `publish = false`, names the package
`starling`, and relies on [`build.rs`](../../build.rs) asserting that
`web/dist/index.html` exists so [`src/report.rs`](../../src/report.rs) can
embed the single-file bundle with `include_str!("../web/dist/index.html")`.
[`src/config.rs`](../../src/config.rs) also embeds
[`examples/local.yaml`](../../examples/local.yaml) and
[`examples/local.toml`](../../examples/local.toml) at compile time, while
[`build.rs`](../../build.rs) compiles [`proto/flock.proto`](../../proto/flock.proto).

Publishing a crate lets Rust users install Starling with a single
`cargo install` command and no Node.js or npm prerequisite. Three constraints
shape this decision:

- **Name availability on crates.io:** Checked on crates.io on 2026-12-04:
  `starling` is already taken (`4.0.0`, an unrelated binary Merkle tree
  crate), whereas `starling-flock` is available (HTTP 404).
- **Embedded asset and privacy boundaries:** `web/dist/index.html` is
  gitignored ([`.gitignore`](../../.gitignore)) and blocked from commits by
  [`.pre-commit-config.yaml`](../../.pre-commit-config.yaml), alongside
  private local workloads, `assets/`, `out/`, `web/node_modules/`, and
  generated reports. Packaging must include the built dashboard without
  committing it to Git or leaking private local files into a published
  `.crate` tarball ([ADR-0004](0004-keep-payloads-out-of-results.md)).
- **Active runtime and documentation work:** Parallel branches
  `feature/oxidizer-runtime` ([ADR-0008](0008-oxidizer-runtime.md)) and
  `docs/safe-public-examples` own `Cargo.toml`, `Cargo.lock`, `build.rs`,
  `src/**`, `examples/**`, and user guides. This record specified the
  packaging, release, and verification design without modifying those files
  before those branches merged ([#14](https://github.com/monk-eee/starling/pull/14)
  and [#12](https://github.com/monk-eee/starling/pull/12)). The packaging
  change landed afterwards in [#15](https://github.com/monk-eee/starling/pull/15).

## Proposal and alternatives

Publish Starling to crates.io as a binary-only package named
`starling-flock` that installs the `starling` executable, using an explicit
`Cargo.toml` `include` allowlist that packages a freshly built
`web/dist/index.html` at release time without committing generated frontend
output to Git.

### Package identity and binary target

- Set `package.name = "starling-flock"` in [`Cargo.toml`](../../Cargo.toml),
  remove `publish = false`, and add crates.io package metadata
  (`repository`, `homepage`, `readme`, `keywords`, and `categories`).
- Declare an explicit binary target:

  ```toml
  [[bin]]
  name = "starling"
  path = "src/main.rs"
  ```

  Users install via `cargo install starling-flock` (or
  `cargo install --locked starling-flock`) and continue invoking `starling`
  with zero Node.js or npm prerequisite.
- Preserve `starling` CLI identity: keep `CARGO_BIN_EXE_starling` working in
  [`tests/cli.rs`](../../tests/cli.rs) and set clap's command name to
  `"starling"` in [`src/main.rs`](../../src/main.rs) so `starling --version`
  continues to print `starling <version>` as expected by
  [`tests/release_smoke.py`](../../tests/release_smoke.py) rather than
  switching to `starling-flock <version>`.
- Keep the crate **binary-only** initially (no `[lib]` target). A public
  Rust library API can be evaluated in a separate proposal later so internal
  modules remain free to evolve without SemVer lock-in.

### Explicit `include` allowlist and embedded dashboard

- Use an explicit `include = [...]` allowlist in `Cargo.toml` — **never** an
  `exclude` block — so private local workloads, `assets/`, `out/`,
  `web/node_modules/`, keys, and generated reports can never enter a `.crate`
  tarball by accident. This keeps packaging aligned with
  [ADR-0004](0004-keep-payloads-out-of-results.md),
  [`.gitignore`](../../.gitignore), and
  [`.pre-commit-config.yaml`](../../.pre-commit-config.yaml).
- Allowlist only the files required to compile and document the binary crate:
  `Cargo.toml`, `Cargo.lock`, `LICENSE`, `README.md`, `build.rs`, `src/**`,
  `proto/flock.proto`, the explicitly named public fixture workloads
  `examples/local.yaml` and `examples/local.toml` (never `examples/**`), and
  `web/dist/index.html`.
- Keep `web/dist/index.html` out of Git. During packaging and release, build
  the single-file dashboard from [`web/package-lock.json`](../../web/package-lock.json):

  ```sh
  npm --prefix web ci
  npm --prefix web run build
  ```

  Then run `cargo package` / `cargo publish` so Cargo packs the generated
  `web/dist/index.html` into the `.crate` archive via the explicit `include`
  list while `web/dist/` remains gitignored. Verify the packaged file list
  with `cargo package --list` and confirm the resulting `.crate` archive
  stays within crates.io's 10 MiB archive size limit.

### MSRV, dependencies, and release automation

- **Published registry dependencies and MSRV:** Publishing to crates.io
  requires every dependency in `Cargo.toml` to resolve from crates.io (no
  local path, private, or Git dependencies), matching the rule already
  documented in [`CONTRIBUTING.md`](../../CONTRIBUTING.md#before-committing)
  and [ADR-0008](0008-oxidizer-runtime.md). Keep `rust-version`
  (currently `1.99`, pinned at `1.99.1` in
  [`rust-toolchain.toml`](../../rust-toolchain.toml)) and `edition = "2024"`
  explicit in `Cargo.toml`, and keep `Cargo.lock` committed and included in
  the binary `.crate` tarball so `cargo install --locked starling-flock`
  reproduces the tested dependency graph.
- **CI packaging verification:** Extend [`.github/workflows/cli.yml`](../../.github/workflows/cli.yml)
  to build the dashboard, run a `cargo package` dry-run, verify
  `cargo package --list` matches the allowlist and contains no forbidden
  local paths or `web/node_modules/`, check the `.crate` size against
  crates.io's 10 MiB limit, install from the packaged `.crate` into a clean
  directory without Node.js, and run both the
  [out-of-checkout CLI smoke test](../../QUICKSTART.md#verify-the-install-and-read-the-logs)
  and [`tests/release_smoke.py`](../../tests/release_smoke.py).
- **Tag-gated publishing and Trusted Publishing:** Publish to crates.io only
  from tested, signed or verified `vMAJOR.MINOR.PATCH` tags on `main` whose
  version matches `Cargo.toml`, `Cargo.lock`,
  [`web/package.json`](../../web/package.json), and
  [`web/package-lock.json`](../../web/package-lock.json) (consistent with
  [`changelog.d/README.md`](../../changelog.d/README.md) and
  [`tests/release_smoke.py`](../../tests/release_smoke.py)). Prefer
  crates.io Trusted Publishing (GitHub Actions OIDC) over long-lived static
  API tokens. Remember that crates.io releases are **immutable** once
  published: a bad release can only be yanked and superseded by a new patch
  version, never overwritten.

### Implementation sequencing and zero-overlap handoff

Defer all implementation edits (`Cargo.toml`, `Cargo.lock`, `build.rs`,
`src/main.rs`, `.github/workflows/`, `QUICKSTART.md`, and the release
changelog fragment) until both `feature/oxidizer-runtime` and
`docs/safe-public-examples` merge to `main`. Sequencing this work after
those merges avoids manifest and documentation conflicts and ensures the
initial `starling-flock` crates.io release ships directly on the pure-`arty`,
zero-Tokio runtime stack specified by [ADR-0008](0008-oxidizer-runtime.md).

### Alternatives considered

- **Stay Git-clone-only (`cargo install --path .`):** Avoids crates.io name
  and tarball maintenance, but imposes higher onboarding friction by forcing
  every native user to clone the repository and install Node.js 22+ and npm
  just to compile and run the CLI.
- **Commit `web/dist/index.html` into Git:** Would let `cargo package` work
  without a frontend build step, but introduces large minified merge diffs,
  risks stale-artifact drift between `web/src/` and the committed bundle,
  and contradicts [`.gitignore`](../../.gitignore) and the
  [opt-in contributor hook](../../CONTRIBUTING.md#optional-pre-commit-hook)
  policy keeping generated output out of version control.
- **Publish as `starling-mcp` or `starling-cli`:** Both are reasonable
  fallback names if `starling` is unavailable. Rejected in favor of
  `starling-flock` because `starling-flock` reflects the project's flock/bird
  identity and remains accurate if supported protocols or interfaces expand
  beyond MCP or a single CLI surface.

## Consequences and verification

### Trade-offs and revisit conditions

- Packaging a prebuilt `web/dist/index.html` inside the `.crate` tarball
  removes the Node.js requirement for end users, at the cost of coupling
  `cargo package` and `cargo publish` to a prior `npm --prefix web ci && npm --prefix web run build`
  step and consuming part of crates.io's 10 MiB tarball limit. Because the
  dashboard source (`web/src/**`) is omitted from the `.crate` archive to
  stay compact and focused on Rust compilation, downstream users rebuilding
  the frontend from source still use the tagged Git source archive.
- Publishing under `starling-flock` while installing the `starling` binary
  means install commands (`cargo install starling-flock`) differ from the
  executable name (`starling`). Documentation must state both names clearly.
- Revisit this design if `web/dist/index.html` approaches crates.io's 10 MiB
  archive cap (for example, if ECharts or dashboard assets grow substantially),
  if crates.io Trusted Publishing is unavailable for the release repository
  and requires an alternative short-lived credential policy, or if a
  supported public Rust library API is requested.

### Verification

These checks were written as requirements before implementation.
[#15](https://github.com/monk-eee/starling/pull/15) implemented them in the
`Package (crates.io)` job of [`.github/workflows/cli.yml`](../../.github/workflows/cli.yml)
using [`tests/package_smoke.py`](../../tests/package_smoke.py); see
[Verify crates.io packaging](../../developer.md#verify-cratesio-packaging).
This record does not report their results:

1. Build the dashboard (`npm --prefix web ci && npm --prefix web run build`)
   and run `cargo package --locked --list` to verify the exact file list:
   `web/dist/index.html`, `examples/local.yaml`, `examples/local.toml`,
   `proto/flock.proto`, `build.rs`, `src/**`, `Cargo.toml`, `Cargo.lock`,
   `LICENSE`, and `README.md` are present, and no private workloads,
   `assets/`, `out/`, `web/node_modules/`, or keys appear.
2. Run `cargo package --locked` (dry-run compilation from the packed archive)
   and check the `.crate` file size is well below 10 MiB.
3. Unpack or install from the generated `.crate` archive into a clean
   directory with no Node.js/npm step, confirm `starling --version` prints
   `starling <version>`, and run both the
   [out-of-checkout CLI smoke test](../../QUICKSTART.md#verify-the-install-and-read-the-logs)
   and `python3 tests/release_smoke.py <installed-binary> <reports-dir> --tag v<version>`.
4. Verify in CI (`.github/workflows/cli.yml`) that packaging fails if
   `web/dist/index.html` is missing or if manifest/lockfile versions drift
   across `Cargo.toml`, `Cargo.lock`, `web/package.json`, and
   `web/package-lock.json`.

A test or observation that would contradict this proposal: if `cargo package`
cannot reliably include gitignored `web/dist/index.html` without `--allow-dirty`
workarounds, if the packed `.crate` archive approaches or exceeds 10 MiB, or
if installing from the `.crate` fails the out-of-checkout smoke test without
a repository checkout or Node.js toolchain.

## Decision history

- 2026-12-04: Proposed in [#11](https://github.com/monk-eee/starling/pull/11).
  Authoring this record did not reserve or publish a crate on crates.io or
  approve a release.
- 2026-12-04: Packaging, CI verification and tag-gated release automation
  implemented in [#15](https://github.com/monk-eee/starling/pull/15).
- 2026-12-08: Accepted by maintainer monk-eee in
  [#34](https://github.com/monk-eee/starling/pull/34).
