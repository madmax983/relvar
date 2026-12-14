# xtask

Relvar's CI as `cargo xtask <task>`, scripted with
[smop](https://crates.io/crates/smop). The GitHub workflows call these same
tasks, so a task that passes locally runs the same commands CI runs. See
[ADR 0006](../docs/adr/0006-ci-in-cargo-xtask.md).

| Task | CI job | Notes |
|------|--------|-------|
| `cargo xtask ci` | (all required jobs below) | local pre-push gate: fmt, clippy, test, build, no-std |
| `cargo xtask fmt [--fix]` | Format Check | |
| `cargo xtask clippy` | Clippy | |
| `cargo xtask test` | Test Suite | release mode |
| `cargo xtask build` | Build | |
| `cargo xtask no-std` | no_std (thumbv8m) | `rustup target add thumbv8m.main-none-eabihf` |
| `cargo xtask coverage` | Code Coverage | needs `cargo-llvm-cov`; writes `lcov.info` |
| `cargo xtask bench` | Benchmarks | writes `<suite>-output.txt` |
| `cargo xtask verus` | Verus proofs | downloads the pinned Verus into `target/verus/` |
| `cargo xtask model-check` | Stateright model checks (deep) | |
| `cargo xtask dst [--seeds N] [--first-seed S]` | Deterministic simulation | 5000 seeds by default; see ADR 0007 |
| `cargo xtask dst --nightly` | Nightly DST (`dst-nightly.yml`) | tonight's 20000 rotating seeds; failure report in `dst-report.md` |
| `cargo xtask docs` | Documentation | `target/doc` with an index page |
| `cargo xtask edge` | Edge release (`edge.yml`) | packages every crate as `<version>-edge.<commits>` plus docs and notes into `target/edge`; publishes nothing (ADR 0009) |

`--dry-run` prints a task's commands without running them.

CI pins Rust 1.100.0; locally, `cargo +1.100.0 xtask <task>` matches it
(nested cargo calls inherit the toolchain).

`cargo xtask verus` first fails on any `assume`, `admit`, `external_body`,
`verifier::external`, `axiom` or `verifier::truncate` in `verify/verus`,
then verifies. Override the pins with `VERUS_RELEASE` and
`VERUS_RUST_TOOLCHAIN`, or point `VERUS` at an installed `verus` binary
(e.g. `VERUS=C:\path\to\verus.exe`).
