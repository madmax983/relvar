# ADR 0006: CI logic in a cargo xtask, scripted with smop

- Status: proposed
- Date: 2026-12-11

## Context

The CI's logic lived in YAML: 19 `no_std` build, lint and test commands in
`ci.yml`, a `grep` for proof escape hatches, a Verus download and the deep
model-check bounds in `verify.yml`, a docs redirect in `docs.yml`. None of
it could be run locally as written, the Verus download used `gh`, which
needs a token, and a change to a job meant reading YAML to find out what
it did.

## Decision

Every job's commands live in the `xtask` workspace crate and run as
`cargo xtask <task>` (alias in `.cargo/config.toml`). The workflows only
check out, install the pinned toolchain, cache, and upload results
(Codecov, Pages, benchmark artifacts and PR comment), with one
`cargo xtask` call per job.

```mermaid
flowchart LR
    subgraph GitHub Actions
        A[checkout + dtolnay/rust-toolchain@1.100.0 + cache] --> B[cargo xtask &lt;task&gt;]
        B --> C[upload: codecov / pages / bench artifact]
    end
    D[developer machine] --> B
    B --> E[xtask/src/tasks.rs: cargo steps]
    B --> F[xtask/src/verus.rs: hatch scan, Verus download, verify]
```

- The scripting uses [smop](https://crates.io/crates/smop) with only the
  `sh`, `fs`, `path`, `env`, `cli` and `re` features, because every xtask
  dependency is compiled by workspace-wide builds. `archive` is left out
  (its zip backend pulls in ~60 crates, C builds among them); the Verus zip
  is unpacked with `unzip` (Windows: bundled `tar`), which also keeps the
  binaries' executable bits.
- A task is a list of `Step`s (program, args, env, optional tee) built as
  data and then run. Unit tests compare each list with the commands the
  workflows ran before this change, and `--dry-run` prints them.
- The Verus release and its Rust toolchain are pinned in
  `xtask/src/verus.rs` (`VERUS_RELEASE`, `VERUS_RUST_TOOLCHAIN` and
  `VERUS=<binary>` override them). The release is fetched with `curl`
  into `target/verus/<version>` on first use, on Linux, macOS or Windows.
- The escape-hatch check is the same regular expression as the old
  `grep`, now in Rust with tests, and still runs before Verus.
- Coverage and docs pass `--workspace --exclude xtask`, so the coverage
  figure and the published docs cover the database crates only, as before.

## Consequences

- `cargo xtask ci` is the local pre-push gate; a green run there runs the
  same commands as CI's required jobs.
- Each job compiles the xtask (debug) before its own work: a few seconds,
  cached by `rust-cache`.
- Adding smop bumped some shared lockfile entries (clap, regex, tempfile,
  libc) to the versions smop requires.
- The toolchain pin is still `dtolnay/rust-toolchain@1.100.0` in every
  workflow, including the Verus job, which now needs Rust to build the
  xtask. Bump all of them together, as before.
