//! A task is a list of [`Step`]s: plain data that tests can compare with the
//! commands CI used to run, and that `--dry-run` prints instead of running.

use std::fmt;
use std::path::{Path, PathBuf};

use smop::{Result, sh};

/// One command of a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    program: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
    tee: Option<PathBuf>,
}

impl Step {
    /// A `cargo` command. It runs the `cargo` that started the xtask, so the
    /// toolchain CI pins is the one every task uses.
    pub fn cargo(args: &[&str]) -> Self {
        Self::new("cargo", args)
    }

    /// Any other program, found on `PATH`.
    pub fn new(program: impl Into<String>, args: &[&str]) -> Self {
        Self {
            program: program.into(),
            args: args.iter().map(ToString::to_string).collect(),
            env: Vec::new(),
            tee: None,
        }
    }

    /// Sets an environment variable for this command only.
    pub fn env(mut self, key: &str, value: impl Into<String>) -> Self {
        self.env.push((key.to_owned(), value.into()));
        self
    }

    /// Copies stdout to `path` as well as the terminal, as `| tee path` does.
    pub fn tee(mut self, path: impl Into<PathBuf>) -> Self {
        self.tee = Some(path.into());
        self
    }

    /// Runs the command in `root`, echoing it first. A failure names the
    /// command and its exit code.
    ///
    /// # Errors
    ///
    /// Returns an error if the command cannot start or exits non-zero.
    pub fn run(&self, root: &Path) -> Result<()> {
        let mut command = if self.program == "cargo" {
            sh::cargo()
        } else {
            sh::cmd(&self.program)
        };
        command = command.args(&self.args).dir(root).echo();
        for (key, value) in &self.env {
            command = command.env(key, value);
        }
        if let Some(path) = &self.tee {
            command = command.log_stdout(root.join(path));
        }
        command.run()
    }
}

impl fmt::Display for Step {
    /// Renders the step as a shell line, e.g.
    /// `RELVAR_MODEL_CHECK_DEPTH=7 cargo test --release`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (key, value) in &self.env {
            write!(f, "{key}={value} ")?;
        }
        f.write_str(&self.program)?;
        for arg in &self.args {
            write!(f, " {arg}")?;
        }
        if let Some(path) = &self.tee {
            write!(f, " | tee {}", path.display())?;
        }
        Ok(())
    }
}

/// Runs each step in order, stopping at the first failure. With `dry_run`,
/// prints the steps instead.
///
/// # Errors
///
/// Returns the first failing step's error.
pub fn run_all(steps: &[Step], root: &Path, dry_run: bool) -> Result<()> {
    for step in steps {
        if dry_run {
            println!("{step}");
        } else {
            step.run(root)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_renders_env_program_args_and_tee() {
        let step = Step::cargo(&["bench", "--bench", "storage"])
            .env("A", "1")
            .tee("out.txt");
        assert_eq!(
            step.to_string(),
            "A=1 cargo bench --bench storage | tee out.txt"
        );
    }

    #[test]
    fn run_reports_a_failing_command() {
        let root = std::env::current_dir().expect("cwd");
        let err = Step::cargo(&["no-such-subcommand-xtask"])
            .run(&root)
            .expect_err("unknown subcommand must fail");
        assert!(
            err.to_string().contains("no-such-subcommand-xtask"),
            "{err}"
        );
    }

    #[test]
    fn run_tees_stdout_to_a_file() {
        let dir = smop::fs::temp_dir().expect("temp dir");
        Step::cargo(&["--version"])
            .tee("version.txt")
            .run(dir.path())
            .expect("cargo --version");
        let text = smop::fs::read_string(dir.path().join("version.txt")).expect("tee file");
        assert!(text.starts_with("cargo "), "{text}");
    }

    #[test]
    fn dry_run_runs_nothing() {
        let root = std::env::current_dir().expect("cwd");
        run_all(&[Step::cargo(&["no-such-subcommand-xtask"])], &root, true)
            .expect("dry run must not execute");
    }
}
