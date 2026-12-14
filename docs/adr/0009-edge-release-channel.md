# ADR 0009: Edge release channel

- Status: proposed
- Date: 2026-12-14

## Context

Relvar has never been released. Anyone who wants to try it has to pick a
trunk commit by hand, with no signal that the commit passed CI and the
TTM verification, and nothing checked that the crates can be packaged at
all: the internal workspace dependencies had no `version`, so
`cargo package` refused the facade, and the workspace `repository` was a
placeholder.

## Decision

An `edge` release channel that follows trunk.

```mermaid
flowchart LR
    P[push to trunk] --> CI[CI]
    P --> V[Verify TTM invariants]
    CI -- completed --> E[edge.yml]
    V -- completed --> E
    E --> G{both passed on this commit?<br/>edge tag not newer?}
    G -- no --> S[skip]
    G -- yes --> X[cargo xtask edge]
    X --> R[publish-edge.sh: move tag + prerelease]
```

- **Cadence:** every trunk push whose `CI` and `Verify TTM invariants`
  runs both succeed. `edge.yml` runs when either finishes; the publish
  script checks both conclusions for the commit, so whichever finishes
  second publishes. It can also be run by hand on trunk.
- **Shape:** one rolling GitHub prerelease and tag, both named `edge`,
  marked prerelease and never "latest". Moving the channel deletes the
  old release and tag and creates them at the new commit; the script
  never moves the tag to an ancestor of where it already is, so a late
  run for an older commit cannot roll the channel back.
- **Version:** crates are packaged as `<workspace version>-edge.<n>`, `n`
  being the number of commits reachable from the release commit. Trunk is
  squash-merged and never rewritten, so `n` only grows. The version is
  stamped into the root `Cargo.toml` (workspace version, and the internal
  dependencies pinned with `=`) only for `cargo package`, then restored;
  the source tree keeps `0.1.0`.
- **Assets:** the four `.crate` files exactly as `cargo package` builds
  them (packaging also builds each from its packaged sources, so a crate
  that cannot be published fails the release), the API docs as a tarball,
  `SHA256SUMS`, and notes listing the commits since the previous edge
  release.
- **Consumption:** `relvar = { git = "...", tag = "edge" }`; the lockfile
  pins the commit, so a project moves only on `cargo update`.
- **Logic in the xtask:** `cargo xtask edge` builds everything into
  `target/edge` and runs locally with no token; only
  `.github/scripts/publish-edge.sh` talks to GitHub (ADR 0006).
- **Not crates.io.** Publishing there is permanent and claims the names;
  that is a separate decision.

## Consequences

- The internal dependencies in `[workspace.dependencies]` now carry
  `version = "0.1.0"`, and `repository` points at the real repository.
  The xtask refuses to stamp a manifest where an internal dependency has
  no version, so a new internal crate must add one (and be added to
  `CRATES` / `INTERNAL_DEPENDENCIES` in `xtask/src/edge.rs`).
- Each trunk merge spends one more Ubuntu job (~2 minutes with cache) on
  packaging and docs.
- The edge release is briefly absent while it is replaced.
- The edge version counts commits, so a fork or a shallow clone computes
  a different number; the workflow checks out full history.
