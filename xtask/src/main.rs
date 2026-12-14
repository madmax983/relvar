//! `cargo xtask <task>`: the Relvar CI, runnable locally.
//!
//! Every CI job's logic lives here, written with [`smop`]. The workflows in
//! `.github/workflows/` only install toolchains, cache, and upload results
//! around a `cargo xtask` call, so running the same task locally runs the
//! same commands CI runs. See `xtask/README.md`.

mod edge;
mod step;
mod tasks;
mod verus;

use std::path::{Path, PathBuf};

use smop::prelude::*;

use crate::step::{Step, run_all};

/// Relvar's CI tasks.
#[derive(Debug, Parser)]
#[command(name = "cargo xtask", about, version)]
struct Cli {
    /// Print the commands instead of running them.
    #[arg(long, global = true)]
    dry_run: bool,

    #[command(subcommand)]
    task: Task,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Subcommand)]
enum Task {
    /// The local pre-push gate: fmt, clippy, test, build and `no_std`.
    Ci,
    /// Check formatting (CI job "Format Check").
    Fmt {
        /// Reformat instead of checking.
        #[arg(long)]
        fix: bool,
    },
    /// Clippy on all targets and features, warnings denied (job "Clippy").
    Clippy,
    /// The full test suite in release mode (job "Test Suite").
    Test,
    /// Release build of everything (job "Build").
    Build,
    /// Every `no_std` build, lint and smoke test on Cortex-M (job "`no_std`").
    /// Needs `rustup target add thumbv8m.main-none-eabihf`.
    NoStd,
    /// Coverage as lcov.info (job "Code Coverage"). Needs cargo-llvm-cov.
    Coverage,
    /// The criterion suites, written to <suite>-output.txt (job "Benchmarks").
    Bench,
    /// Verus proofs in verify/verus, downloading the pinned Verus on first use
    /// (job "Verus proofs"). `VERUS=<path>` uses a local binary instead.
    Verus,
    /// Stateright model checks at the deep bounds (job "Stateright model checks").
    ModelCheck,
    /// Deterministic simulation testing over many seeds (job "Deterministic
    /// simulation"). A failure prints the seed that replays it.
    Dst {
        /// How many seeds to run.
        #[arg(long, default_value_t = tasks::DST_SEEDS)]
        seeds: u64,
        /// The first seed.
        #[arg(long, default_value_t = 0)]
        first_seed: u64,
        /// Tonight's rotating range instead (workflow "Nightly DST"):
        /// 20000 seeds that start where yesterday's ended, with a failure
        /// report in dst-report.md. Ignores --seeds and --first-seed.
        #[arg(long)]
        nightly: bool,
    },
    /// API docs into target/doc with an index page (workflow "Documentation").
    Docs,
    /// The edge prerelease from HEAD into target/edge: every crate packaged
    /// as `<version>-edge.<commits>`, the API docs and release notes
    /// (workflow "Edge release", ADR 0009). Publishes nothing.
    Edge,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let root = path::workspace_root()?;
    run(cli.task, &root, cli.dry_run)
}

fn run(task: Task, root: &Path, dry_run: bool) -> Result<()> {
    let steps: Vec<Step> = match task {
        Task::Ci => tasks::ci(),
        Task::Fmt { fix } => tasks::fmt(fix),
        Task::Clippy => tasks::clippy(),
        Task::Test => tasks::test(),
        Task::Build => tasks::build(),
        Task::NoStd => tasks::no_std(),
        Task::Coverage => tasks::coverage(),
        Task::Bench => tasks::bench(),
        Task::ModelCheck => tasks::model_check(),
        Task::Dst { nightly: true, .. } => {
            let day = utc_day()?;
            println!(
                "nightly DST, UTC day {day}: seeds {} to {}",
                tasks::nightly_first_seed(day),
                tasks::nightly_first_seed(day) + tasks::NIGHTLY_DST_SEEDS - 1
            );
            tasks::dst_nightly(day)
        }
        Task::Dst {
            seeds, first_seed, ..
        } => tasks::dst(seeds, first_seed),
        Task::Verus => return verus::run(root, &target_dir(root)?, dry_run),
        Task::Docs => {
            run_all(&tasks::docs(), root, dry_run)?;
            let doc_dir = target_dir(root)?.join("doc");
            if dry_run {
                println!("write {}", doc_dir.join("index.html").display());
                return Ok(());
            }
            return tasks::write_docs_index(&doc_dir);
        }
        Task::Edge => {
            let target = target_dir(root)?;
            return edge::run(root, &target, &target.join("edge"), dry_run);
        }
    };
    run_all(&steps, root, dry_run)
}

/// Days since the Unix epoch, UTC: which nightly seed range runs today.
fn utc_day() -> Result<u64> {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("the clock is before 1970")?;
    Ok(since.as_secs() / 86_400)
}

/// Cargo's target directory: `CARGO_TARGET_DIR` (relative to the workspace
/// root) or `<root>/target`.
fn target_dir(root: &Path) -> Result<PathBuf> {
    Ok(env::var_opt::<PathBuf>("CARGO_TARGET_DIR")?
        .map_or_else(|| root.join("target"), |dir| root.join(dir)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_definition_is_valid() {
        use smop::prelude::clap::CommandFactory;
        Cli::command().debug_assert();
    }

    #[test]
    fn every_task_name_parses() {
        for name in [
            "ci",
            "fmt",
            "clippy",
            "test",
            "build",
            "no-std",
            "coverage",
            "bench",
            "verus",
            "model-check",
            "dst",
            "docs",
            "edge",
        ] {
            Cli::try_parse_from(["cargo xtask", name]).expect(name);
        }
        let cli =
            Cli::try_parse_from(["cargo xtask", "fmt", "--fix", "--dry-run"]).expect("fmt --fix");
        assert_eq!(cli.task, Task::Fmt { fix: true });
        assert!(cli.dry_run);
        let cli = Cli::try_parse_from(["cargo xtask", "dst", "--seeds", "9", "--first-seed", "3"])
            .expect("dst");
        assert_eq!(
            cli.task,
            Task::Dst {
                seeds: 9,
                first_seed: 3,
                nightly: false,
            }
        );
    }

    #[test]
    fn dry_run_of_every_task_succeeds_without_running_anything() {
        let root = path::workspace_root().expect("workspace root");
        for task in [
            Task::Ci,
            Task::Fmt { fix: false },
            Task::Clippy,
            Task::Test,
            Task::Build,
            Task::NoStd,
            Task::Coverage,
            Task::Bench,
            Task::Verus,
            Task::ModelCheck,
            Task::Dst {
                seeds: 1,
                first_seed: 0,
                nightly: false,
            },
            Task::Dst {
                seeds: 1,
                first_seed: 0,
                nightly: true,
            },
            Task::Docs,
            Task::Edge,
        ] {
            run(task, &root, true).expect("dry run");
        }
    }

    #[test]
    fn nightly_flag_parses_and_today_is_after_2025() {
        let cli = Cli::try_parse_from(["cargo xtask", "dst", "--nightly"]).expect("nightly");
        assert!(matches!(cli.task, Task::Dst { nightly: true, .. }));
        assert!(utc_day().expect("clock") > 20_088);
    }

    #[test]
    fn target_dir_defaults_under_the_root() {
        // CARGO_TARGET_DIR may be set by whoever runs the tests; only check
        // the default when it is not.
        if std::env::var_os("CARGO_TARGET_DIR").is_none() {
            assert_eq!(
                target_dir(Path::new("/r")).expect("target"),
                Path::new("/r/target")
            );
        }
    }
}
