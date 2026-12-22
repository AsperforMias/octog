# Writing CI workflows

This repository is a Rust project; the CI baseline is established in `.github/workflows/ci.yml`. When adding or changing a workflow, follow these rules:

- **Command first, automation second**: CI only automates commands that already exist locally. If a command does not exist yet, establish the command and its documentation before adding the workflow. Current `cargo` commands match `docs/PROJECT_SPEC.md` §18.3 one-for-one.
- **Workspace is a hard prerequisite**: Phase 0 is delivered; when a job probes for the root `Cargo.toml` (the root product package declaring `[package]`, RFC 0291) and `crates/*/Cargo.toml`, a missing manifest must fail rather than skip cargo checks. The sqlx offline metadata check probes for `sqlx` in the root package and `crates/` manifests and must not degrade to "not applicable" because of where the product package lives.
- **Reuse setup and cache**: maintain shared Rust toolchain / cargo cache steps in one place instead of copy-pasting install logic into every job. Preserve dependency versions and hashes, and support cache misses and upstream fallbacks.
- **Pinned toolchain**: Rust build, test, and lint use one pinned version matching `rust-toolchain.toml` (currently 1.95.0). CI acceptance commands match spec §18.3 exactly, including `--locked`; dependency or lockfile changes must explicitly commit `Cargo.lock`.
- **Architecture check is a separate job**: `tools/archcheck` (`cargo run --locked --quiet -p octog-archcheck`) enforces dependency direction, Ports purity (spec §3.2 / §4.6), and spec §3.1 path conformance and must not be downgraded to an optional step; this job needs only the Rust toolchain and introduces no other runtime.
- **Test-isolation check is a separate job**: `cargo run --locked --quiet -p octog-archcheck --bin octog-test-isolation` runs the spec §3.3 TI-1 / TI-2 rules and likewise must not be skipped or relaxed.
- **Reproducible locally**: every check in CI should produce the same result locally with the same command. When reporting verification, state the commit and the specific job; an earlier green run does not mean the current change passes.
- **Diagnose failures, do not bypass them**: distinguish queuing, dependency download, process startup, and test execution time. Do not mask problems by rerunning repeatedly, weakening assertions, blindly adding timeouts, or capping concurrency.
- **Never commit credentials**: secrets go only through GitHub Secrets / OIDC, never into scripts, logs, or artifacts. Third-party actions used in workflows are pinned to a version or commit SHA.
- **Least privilege**: declare `permissions` explicitly, read-only by default; deployment workflows raise privileges separately.
- **Defer security-boundary claims**: a green CI run only proves the tested commands passed; it does not mean a real Engine, real MCP Server, or external side effects have been verified. State the actual verification scope honestly in the PR.
