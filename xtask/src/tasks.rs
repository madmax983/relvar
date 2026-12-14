//! The cargo-only tasks, one per CI job. Each returns the exact commands the
//! job runs; `.github/workflows/*.yml` only installs toolchains and uploads
//! results around them.

use std::path::Path;

use smop::{Context, Result, fs};

use crate::step::Step;

/// The bare-metal target the `no_std` builds are checked against.
pub const NO_STD_TARGET: &str = "thumbv8m.main-none-eabihf";

/// `cargo fmt` over the whole workspace; checks unless `fix` is set.
pub fn fmt(fix: bool) -> Vec<Step> {
    if fix {
        vec![Step::cargo(&["fmt", "--all"])]
    } else {
        vec![Step::cargo(&["fmt", "--all", "--", "--check"])]
    }
}

/// Clippy on every target and feature, warnings denied.
pub fn clippy() -> Vec<Step> {
    vec![Step::cargo(&[
        "clippy",
        "--all-targets",
        "--all-features",
        "--",
        "-D",
        "warnings",
    ])]
}

/// The full test suite, in release mode as CI runs it.
pub fn test() -> Vec<Step> {
    vec![Step::cargo(&["test", "--all-features", "--release"])]
}

/// A release build of everything.
pub fn build() -> Vec<Step> {
    vec![Step::cargo(&["build", "--release", "--all-features"])]
}

/// Builds, lints and smoke-tests every `no_std` configuration.
///
/// Default features of relvar-core and relvar-storage-core are `#![no_std]`
/// plus `alloc`; the facade's `--no-default-features` build is too, with or
/// without `storage` (issue #1250). The host clippy job runs with
/// `--all-features` and never sees these cfgs, so they are linted here on the
/// bare-metal target itself.
pub fn no_std() -> Vec<Step> {
    let t = NO_STD_TARGET;
    vec![
        Step::cargo(&["build", "-p", "relvar-core", "--target", t]),
        Step::cargo(&["build", "-p", "relvar-storage-core", "--target", t]),
        Step::cargo(&[
            "build",
            "-p",
            "relvar-core",
            "--no-default-features",
            "--target",
            t,
        ]),
        Step::cargo(&[
            "build",
            "-p",
            "relvar-storage-core",
            "--no-default-features",
            "--target",
            t,
        ]),
        Step::cargo(&[
            "build",
            "-p",
            "relvar",
            "--no-default-features",
            "--target",
            t,
        ]),
        Step::cargo(&[
            "build",
            "-p",
            "relvar",
            "--no-default-features",
            "--release",
            "--target",
            t,
        ]),
        no_std_clippy("relvar-core", &[]),
        no_std_clippy("relvar-storage-core", &[]),
        no_std_clippy("relvar", &[]),
        Step::cargo(&["test", "-p", "relvar-core"]),
        Step::cargo(&["test", "-p", "relvar-storage-core"]),
        Step::cargo(&["test", "-p", "relvar", "--no-default-features"]),
        Step::cargo(&[
            "check",
            "-p",
            "relvar",
            "--no-default-features",
            "--features",
            "std",
            "--all-targets",
        ]),
        Step::cargo(&[
            "build",
            "-p",
            "relvar-storage",
            "--no-default-features",
            "--target",
            t,
        ]),
        no_std_clippy("relvar-storage", &[]),
        Step::cargo(&[
            "build",
            "-p",
            "relvar",
            "--no-default-features",
            "--features",
            "storage",
            "--target",
            t,
        ]),
        no_std_clippy("relvar", &["--features", "storage"]),
        Step::cargo(&[
            "test",
            "-p",
            "relvar-storage",
            "--no-default-features",
            "--test",
            "engine_on_memory",
        ]),
        Step::cargo(&[
            "test",
            "-p",
            "relvar",
            "--no-default-features",
            "--features",
            "storage",
            "--test",
            "open_on_provider",
        ]),
    ]
}

fn no_std_clippy(package: &str, extra: &[&str]) -> Step {
    let mut args = vec!["clippy", "-p", package, "--no-default-features"];
    args.extend_from_slice(extra);
    args.extend_from_slice(&["--target", NO_STD_TARGET, "--", "-D", "warnings"]);
    Step::cargo(&args)
}

/// Line coverage as `lcov.info`, which CI uploads to Codecov. The xtask
/// itself is left out so the figure covers the database crates only.
pub fn coverage() -> Vec<Step> {
    vec![Step::cargo(&[
        "llvm-cov",
        "--all-features",
        "--workspace",
        "--exclude",
        "xtask",
        "--lcov",
        "--output-path",
        "lcov.info",
    ])]
}

/// The criterion suites, each also written to `<suite>-output.txt` for the
/// CI artifact and PR comment.
pub fn bench() -> Vec<Step> {
    ["storage", "algebra", "database"]
        .into_iter()
        .map(|suite| {
            Step::cargo(&[
                "bench",
                "--bench",
                suite,
                "--",
                "--output-format",
                "bencher",
            ])
            .tee(format!("{suite}-output.txt"))
        })
        .collect()
}

/// The Stateright model checks at CI's deep bounds. The test suite runs them
/// shallow; here each explores every operation sequence up to the bound
/// against the real code (see docs/ttm-invariants.md).
pub fn model_check() -> Vec<Step> {
    vec![
        // Persistent engine refines the snapshot-isolation model.
        Step::cargo(&[
            "test",
            "--release",
            "-p",
            "relvar-storage",
            "--test",
            "ttm_model_check",
            "--",
            "--nocapture",
        ])
        .env("RELVAR_MODEL_CHECK_DEPTH", "7"),
        // Golden Rule on the real Database (5 in memory, 4 persistent with
        // crashes).
        Step::cargo(&[
            "test",
            "--release",
            "-p",
            "relvar",
            "--test",
            "ttm_golden_rule_model_check",
            "--",
            "--nocapture",
        ])
        .env("RELVAR_MODEL_CHECK_DEPTH", "5"),
    ]
}

/// Seeds `cargo xtask dst` runs by default (about 30 s in release mode).
pub const DST_SEEDS: u64 = 5_000;

/// Deterministic simulation testing (ADR 0007): the engine on simulated
/// disks that lose unflushed writes, tear pages and fail I/O, one seeded
/// workload per seed from `first_seed`. The test suite runs 48 seeds; this
/// runs `seeds`. A failure prints the seed and the command that replays it.
pub fn dst(seeds: u64, first_seed: u64) -> Vec<Step> {
    vec![
        Step::cargo(&[
            "test",
            "--release",
            "-p",
            "relvar-storage",
            "--features",
            "sim",
            "--test",
            "dst",
            "--",
            "--nocapture",
        ])
        .env("RELVAR_DST_SEEDS", seeds.to_string())
        .env("RELVAR_DST_FIRST_SEED", first_seed.to_string()),
    ]
}

/// Seeds one nightly DST run covers.
pub const NIGHTLY_DST_SEEDS: u64 = 20_000;

/// Where `cargo xtask dst --nightly` writes its failure report (relative
/// to the workspace root). The nightly workflow files it as an issue.
pub const DST_REPORT: &str = "dst-report.md";

/// The first seed of the nightly run on UTC day `day` (days since the Unix
/// epoch): each night sweeps the next [`NIGHTLY_DST_SEEDS`] seeds, so no
/// seed runs twice and every range is reproducible from the date.
pub const fn nightly_first_seed(day: u64) -> u64 {
    day.saturating_mul(NIGHTLY_DST_SEEDS)
}

/// The nightly DST run for UTC day `day`: [`NIGHTLY_DST_SEEDS`] seeds
/// starting at [`nightly_first_seed`], with a failure report in
/// [`DST_REPORT`].
pub fn dst_nightly(day: u64) -> Vec<Step> {
    dst(NIGHTLY_DST_SEEDS, nightly_first_seed(day))
        .into_iter()
        .map(|step| step.env("RELVAR_DST_REPORT", DST_REPORT))
        .collect()
}

/// API docs for the database crates (not the xtask).
pub fn docs() -> Vec<Step> {
    vec![Step::cargo(&[
        "doc",
        "--no-deps",
        "--all-features",
        "--workspace",
        "--exclude",
        "xtask",
    ])]
}

/// The page that sends the docs root to the facade crate.
/// `--enable-index-page` is nightly-only, so stable needs this redirect.
pub const DOCS_INDEX: &str = "<meta http-equiv=\"refresh\" content=\"0; url=relvar/index.html\">\n";

/// Writes [`DOCS_INDEX`] as `index.html` in the rustdoc output directory.
///
/// # Errors
///
/// Returns an error if the file cannot be written.
pub fn write_docs_index(doc_dir: &Path) -> Result<()> {
    fs::write_string(doc_dir.join("index.html"), DOCS_INDEX)
        .with_context(|| format!("writing the docs index in {}", doc_dir.display()))
}

/// The local pre-push gate: every check of the CI workflow's required jobs
/// that needs nothing beyond rustup components (fmt, clippy, test, build,
/// `no_std`).
pub fn ci() -> Vec<Step> {
    [fmt(false), clippy(), test(), build(), no_std()].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(steps: &[Step]) -> Vec<String> {
        steps.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn fmt_checks_by_default_and_fixes_on_request() {
        assert_eq!(lines(&fmt(false)), ["cargo fmt --all -- --check"]);
        assert_eq!(lines(&fmt(true)), ["cargo fmt --all"]);
    }

    #[test]
    fn single_command_jobs_match_the_old_workflow() {
        assert_eq!(
            lines(&clippy()),
            ["cargo clippy --all-targets --all-features -- -D warnings"]
        );
        assert_eq!(lines(&test()), ["cargo test --all-features --release"]);
        assert_eq!(lines(&build()), ["cargo build --release --all-features"]);
    }

    #[test]
    fn no_std_covers_every_configuration_of_the_old_job() {
        let t = NO_STD_TARGET;
        let expected = [
            format!("cargo build -p relvar-core --target {t}"),
            format!("cargo build -p relvar-storage-core --target {t}"),
            format!("cargo build -p relvar-core --no-default-features --target {t}"),
            format!("cargo build -p relvar-storage-core --no-default-features --target {t}"),
            format!("cargo build -p relvar --no-default-features --target {t}"),
            format!("cargo build -p relvar --no-default-features --release --target {t}"),
            format!(
                "cargo clippy -p relvar-core --no-default-features --target {t} -- -D warnings"
            ),
            format!(
                "cargo clippy -p relvar-storage-core --no-default-features --target {t} -- -D warnings"
            ),
            format!("cargo clippy -p relvar --no-default-features --target {t} -- -D warnings"),
            "cargo test -p relvar-core".to_owned(),
            "cargo test -p relvar-storage-core".to_owned(),
            "cargo test -p relvar --no-default-features".to_owned(),
            "cargo check -p relvar --no-default-features --features std --all-targets".to_owned(),
            format!("cargo build -p relvar-storage --no-default-features --target {t}"),
            format!(
                "cargo clippy -p relvar-storage --no-default-features --target {t} -- -D warnings"
            ),
            format!("cargo build -p relvar --no-default-features --features storage --target {t}"),
            format!(
                "cargo clippy -p relvar --no-default-features --features storage --target {t} -- -D warnings"
            ),
            "cargo test -p relvar-storage --no-default-features --test engine_on_memory".to_owned(),
            "cargo test -p relvar --no-default-features --features storage --test open_on_provider"
                .to_owned(),
        ];
        assert_eq!(lines(&no_std()), expected);
    }

    #[test]
    fn coverage_and_docs_leave_out_the_xtask() {
        assert_eq!(
            lines(&coverage()),
            [
                "cargo llvm-cov --all-features --workspace --exclude xtask --lcov --output-path lcov.info"
            ]
        );
        assert_eq!(
            lines(&docs()),
            ["cargo doc --no-deps --all-features --workspace --exclude xtask"]
        );
    }

    #[test]
    fn bench_tees_each_suite_to_its_output_file() {
        assert_eq!(
            lines(&bench()),
            [
                "cargo bench --bench storage -- --output-format bencher | tee storage-output.txt",
                "cargo bench --bench algebra -- --output-format bencher | tee algebra-output.txt",
                "cargo bench --bench database -- --output-format bencher | tee database-output.txt",
            ]
        );
    }

    #[test]
    fn model_check_runs_at_the_deep_bounds() {
        assert_eq!(
            lines(&model_check()),
            [
                "RELVAR_MODEL_CHECK_DEPTH=7 cargo test --release -p relvar-storage --test ttm_model_check -- --nocapture",
                "RELVAR_MODEL_CHECK_DEPTH=5 cargo test --release -p relvar --test ttm_golden_rule_model_check -- --nocapture",
            ]
        );
    }

    #[test]
    fn dst_sweeps_the_requested_seeds() {
        assert_eq!(
            lines(&dst(DST_SEEDS, 0)),
            [
                "RELVAR_DST_SEEDS=5000 RELVAR_DST_FIRST_SEED=0 cargo test --release -p relvar-storage --features sim --test dst -- --nocapture"
            ]
        );
        assert_eq!(
            lines(&dst(10, 7)),
            [
                "RELVAR_DST_SEEDS=10 RELVAR_DST_FIRST_SEED=7 cargo test --release -p relvar-storage --features sim --test dst -- --nocapture"
            ]
        );
    }

    #[test]
    fn nightly_dst_rotates_through_disjoint_seed_ranges() {
        assert_eq!(nightly_first_seed(0), 0);
        assert_eq!(nightly_first_seed(1), NIGHTLY_DST_SEEDS);
        assert_eq!(
            nightly_first_seed(20_800) + NIGHTLY_DST_SEEDS,
            nightly_first_seed(20_801)
        );
        assert_eq!(nightly_first_seed(u64::MAX), u64::MAX);
        assert_eq!(
            lines(&dst_nightly(2)),
            [
                "RELVAR_DST_SEEDS=20000 RELVAR_DST_FIRST_SEED=40000 RELVAR_DST_REPORT=dst-report.md cargo test --release -p relvar-storage --features sim --test dst -- --nocapture"
            ]
        );
    }

    #[test]
    fn ci_runs_the_required_jobs_in_order() {
        let all = ci();
        let expected: Vec<Step> = [fmt(false), clippy(), test(), build(), no_std()].concat();
        assert_eq!(all, expected);
        assert_eq!(all[0].to_string(), "cargo fmt --all -- --check");
    }

    #[test]
    fn docs_index_redirects_to_the_facade() {
        let dir = fs::temp_dir().expect("temp dir");
        write_docs_index(dir.path()).expect("write index");
        let html = fs::read_string(dir.path().join("index.html")).expect("read index");
        assert_eq!(html, DOCS_INDEX);
        assert!(html.contains("url=relvar/index.html"));
    }
}
