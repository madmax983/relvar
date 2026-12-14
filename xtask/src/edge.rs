//! `cargo xtask edge`: build the edge prerelease from the current commit.
//!
//! The edge channel is a rolling GitHub prerelease tagged `edge` that
//! follows trunk (ADR 0009). This task builds everything the release
//! carries into `target/edge/`; `.github/scripts/publish-edge.sh`
//! uploads it. Nothing here talks to GitHub or crates.io, so the task runs
//! the same way locally.
//!
//! The crates are packaged as `<workspace version>-edge.<n>`, where `n` is
//! the number of commits reachable from the release commit: it grows with
//! every trunk merge, so a later edge build always has a higher version.
//! The version is written into the root `Cargo.toml` only while
//! `cargo package` runs, and the manifest and lockfile are put back
//! afterwards whether packaging succeeds or not.

use std::path::{Path, PathBuf};

use smop::anyhow::bail;
use smop::{Context, Result, env, fs, sh};

use crate::step::{Step, run_all};
use crate::tasks;

/// The tag (and release name) the edge channel moves along trunk.
pub const EDGE_TAG: &str = "edge";

/// The crates the edge release packages, in dependency order. The xtask is
/// not published.
pub const CRATES: [&str; 4] = [
    "relvar-core",
    "relvar-storage-core",
    "relvar-storage",
    "relvar",
];

/// The crates other members depend on through `[workspace.dependencies]`;
/// their entries are pinned to the edge version. The facade has no
/// dependents.
pub const INTERNAL_DEPENDENCIES: [&str; 3] =
    ["relvar-core", "relvar-storage-core", "relvar-storage"];

/// The most commits listed in the notes when there is no earlier edge
/// release to diff against.
pub const MAX_NOTES_COMMITS: usize = 50;

/// The edge version for a workspace at `base` with `commits` commits:
/// `0.1.0` and 1271 give `0.1.0-edge.1271`.
pub fn edge_version(base: &str, commits: u64) -> String {
    format!("{base}-edge.{commits}")
}

/// The `[workspace.package]` version in the root manifest.
///
/// # Errors
///
/// Returns an error if the section or its `version` line is missing.
pub fn workspace_version(manifest: &str) -> Result<String> {
    let mut in_package = false;
    for line in manifest.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_package = trimmed == "[workspace.package]";
        } else if in_package && let Some(version) = quoted_value(trimmed, "version") {
            return Ok(version.to_owned());
        }
    }
    bail!("no version in [workspace.package] of the root Cargo.toml")
}

/// The root manifest with the workspace version set to `version`, and every
/// internal crate dependency pinned to exactly that version, so the
/// packaged crates depend on each other's edge builds.
///
/// # Errors
///
/// Returns an error if the workspace version or the dependency entry of any
/// of [`INTERNAL_DEPENDENCIES`] cannot be found, so a manifest change that this misses
/// fails the release instead of packaging a mixed version.
pub fn stamp_manifest(manifest: &str, version: &str) -> Result<String> {
    let old = workspace_version(manifest)?;
    let old_field = format!("version = \"{old}\"");
    let mut section = String::new();
    let mut stamped_package = false;
    let mut stamped_deps: Vec<&str> = Vec::new();
    let mut out = String::with_capacity(manifest.len() + 64);
    for line in manifest.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            trimmed.clone_into(&mut section);
        }
        let mut line = line.to_owned();
        if section == "[workspace.package]" && trimmed == old_field {
            line = line.replace(&old_field, &format!("version = \"{version}\""));
            stamped_package = true;
        } else if section == "[workspace.dependencies]"
            && let Some(name) = INTERNAL_DEPENDENCIES
                .iter()
                .find(|name| trimmed.starts_with(&format!("{name} =")))
        {
            if !line.contains(&old_field) {
                bail!("the workspace dependency on {name} does not say {old_field}");
            }
            line = line.replace(&old_field, &format!("version = \"={version}\""));
            stamped_deps.push(name);
        }
        out.push_str(&line);
    }
    if !stamped_package {
        bail!("could not set the [workspace.package] version");
    }
    for name in INTERNAL_DEPENDENCIES {
        if !stamped_deps.contains(&name) {
            bail!("no [workspace.dependencies] entry for {name}");
        }
    }
    Ok(out)
}

/// `"value"` from a `key = "value"` line, if the line is exactly that.
fn quoted_value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(key)?.trim_start().strip_prefix('=')?;
    rest.trim().strip_prefix('"')?.strip_suffix('"')
}

/// What the edge release is built from: the commit and its edge version,
/// and the commit the previous edge release pointed at, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdgeBuild {
    /// The full SHA of the release commit.
    pub sha: String,
    /// The packaged version, from [`edge_version`].
    pub version: String,
    /// The previous `edge` tag's commit, when it is an ancestor of `sha`.
    pub previous: Option<String>,
}

impl EdgeBuild {
    /// Where `cargo package` writes the `.crate` file of `name`.
    pub fn crate_file(&self, target: &Path, name: &str) -> PathBuf {
        target
            .join("package")
            .join(format!("{name}-{}.crate", self.version))
    }

    /// The `git log` range the release notes list.
    pub fn log_range(&self) -> String {
        self.previous
            .as_ref()
            .map_or_else(|| self.sha.clone(), |prev| format!("{prev}..{}", self.sha))
    }
}

/// The commands that build the release: package every crate (verifying
/// each builds from its packaged sources), then the API docs.
pub fn steps() -> Vec<Step> {
    let mut steps = vec![Step::cargo(&[
        "package",
        "--workspace",
        "--exclude",
        "xtask",
        "--allow-dirty",
    ])];
    steps.extend(tasks::docs());
    steps
}

/// The release notes, in Markdown: what the build is, how to depend on it,
/// and the commits since the previous edge release.
pub fn notes(build: &EdgeBuild, repository: &str, commits: &[String]) -> String {
    let short = build.sha.get(..12).unwrap_or(&build.sha);
    let mut notes = format!(
        "Rolling prerelease of trunk at `{short}`, packaged as version `{version}`. \
         It moves on every trunk merge that passes CI, so it may break at any time.\n\n\
         Depend on it from git (Cargo.lock pins the commit):\n\n\
         ```toml\n\
         relvar = {{ git = \"https://github.com/{repository}\", tag = \"{EDGE_TAG}\" }}\n\
         ```\n\n\
         The assets are the crates exactly as `cargo package` builds them \
         (`relvar-*-{version}.crate`), the API docs \
         (`relvar-docs-{version}.tar.gz`) and their `SHA256SUMS`. \
         Nothing is published to crates.io.\n\n",
        version = build.version,
    );
    if build.previous.is_some() {
        notes.push_str("## Changes since the previous edge release\n\n");
    } else {
        notes.push_str("## Latest changes (up to ");
        notes.push_str(&MAX_NOTES_COMMITS.to_string());
        notes.push_str(" commits)\n\n");
    }
    if commits.is_empty() {
        notes.push_str("No new commits.\n");
    }
    for commit in commits {
        notes.push_str("- ");
        notes.push_str(commit);
        notes.push('\n');
    }
    notes
}

/// Reads what the build needs from git.
fn describe(root: &Path) -> Result<EdgeBuild> {
    let git = |args: &[&str]| sh::cmd("git").args(args).dir(root).output();
    let sha = git(&["rev-parse", "HEAD"])?.trim().to_owned();
    let commits: u64 = git(&["rev-list", "--count", "HEAD"])?
        .trim()
        .parse()
        .context("git rev-list --count printed a non-number")?;
    let manifest = fs::read_string(root.join("Cargo.toml"))?;
    let version = edge_version(&workspace_version(&manifest)?, commits);
    let tag = format!("refs/tags/{EDGE_TAG}^{{commit}}");
    let previous = git(&["rev-parse", "-q", "--verify", &tag])
        .ok()
        .map(|out| out.trim().to_owned())
        .filter(|prev| !prev.is_empty() && *prev != sha)
        .filter(|prev| {
            sh::cmd("git")
                .args(["merge-base", "--is-ancestor", prev.as_str(), sha.as_str()])
                .dir(root)
                .success()
                .unwrap_or(false)
        });
    Ok(EdgeBuild {
        sha,
        version,
        previous,
    })
}

/// The one-line commit subjects for the notes, newest first.
fn commit_lines(root: &Path, build: &EdgeBuild) -> Result<Vec<String>> {
    let max = format!("--max-count={MAX_NOTES_COMMITS}");
    let mut args = vec!["log", "--no-merges", "--format=%s (%h)"];
    if build.previous.is_none() {
        args.push(&max);
    }
    let range = build.log_range();
    args.push(&range);
    sh::cmd("git").args(args).dir(root).output_lines()
}

/// `owner/name` of the repository: `GITHUB_REPOSITORY` in Actions, else
/// the upstream.
fn repository() -> Result<String> {
    Ok(env::var_opt::<String>("GITHUB_REPOSITORY")?
        .unwrap_or_else(|| "madmax983/relvar".to_owned()))
}

/// Builds the edge release into `dist`: the packaged crates, a docs
/// tarball and `notes.md`. With `dry_run`, prints the plan instead.
///
/// # Errors
///
/// Returns an error if git, packaging or the docs build fails, or the root
/// manifest cannot be stamped. The manifest and lockfile are restored
/// either way.
pub fn run(root: &Path, target: &Path, dist: &Path, dry_run: bool) -> Result<()> {
    let build = describe(root)?;
    println!("edge release {} from {}", build.version, build.sha);
    let doc_tarball = dist.join(format!("relvar-docs-{}.tar.gz", build.version));
    if dry_run {
        println!("stamp Cargo.toml with {}", build.version);
        run_all(&steps(), root, true)?;
        println!("restore Cargo.toml and Cargo.lock");
        println!("write {}", dist.join("notes.md").display());
        println!("tar -czf {} -C <target> doc", doc_tarball.display());
        return Ok(());
    }

    let manifest_path = root.join("Cargo.toml");
    let lock_path = root.join("Cargo.lock");
    let manifest = fs::read_string(&manifest_path)?;
    let lock = fs::read_string(&lock_path)?;
    fs::write_string(&manifest_path, stamp_manifest(&manifest, &build.version)?)?;
    let packaged = run_all(&steps(), root, false);
    fs::write_string(&manifest_path, &manifest)?;
    fs::write_string(&lock_path, &lock)?;
    packaged?;

    tasks::write_docs_index(&target.join("doc"))?;
    fs::remove_if_exists(dist)?;
    fs::create_dir_all(dist)?;
    for name in CRATES {
        let file = build.crate_file(target, name);
        let file_name = file.file_name().context("crate file has no name")?;
        fs::copy(&file, dist.join(file_name))?;
    }
    sh::cmd("tar")
        .arg("-czf")
        .arg(&doc_tarball)
        .arg("-C")
        .arg(target)
        .arg("doc")
        .dir(root)
        .echo()
        .run()?;
    let commits = commit_lines(root, &build)?;
    fs::write_string(
        dist.join("notes.md"),
        notes(&build, &repository()?, &commits),
    )?;
    fs::write_string(dist.join("version.txt"), format!("{}\n", build.version))?;
    println!("edge release written to {}", dist.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = "\
[workspace]
members = [\"relvar\"]

[workspace.package]
version = \"0.1.0\"
edition = \"2024\"

[workspace.dependencies]
postcard = { version = \"0.1.0\", default-features = false }
relvar-core = { path = \"relvar-core\", version = \"0.1.0\" }
relvar-storage = { path = \"relvar-storage\", version = \"0.1.0\", default-features = false }
relvar-storage-core = { path = \"relvar-storage-core\", version = \"0.1.0\" }
";

    fn build(previous: Option<&str>) -> EdgeBuild {
        EdgeBuild {
            sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            version: "0.1.0-edge.7".to_owned(),
            previous: previous.map(ToOwned::to_owned),
        }
    }

    #[test]
    fn edge_version_appends_the_commit_count() {
        assert_eq!(edge_version("0.1.0", 1271), "0.1.0-edge.1271");
    }

    #[test]
    fn workspace_version_reads_the_package_section_only() {
        assert_eq!(workspace_version(MANIFEST).expect("version"), "0.1.0");
        assert!(workspace_version("[package]\nversion = \"1.0.0\"\n").is_err());
    }

    #[test]
    fn stamp_sets_the_version_and_pins_internal_crates() {
        let stamped = stamp_manifest(MANIFEST, "0.1.0-edge.7").expect("stamp");
        assert!(stamped.contains("[workspace.package]\nversion = \"0.1.0-edge.7\"\n"));
        for name in INTERNAL_DEPENDENCIES {
            assert!(
                stamped
                    .lines()
                    .any(|l| l.starts_with(&format!("{name} =")) && l.contains("\"=0.1.0-edge.7\"")),
                "{name} not pinned:\n{stamped}"
            );
        }
        // Third-party dependencies that happen to share the version stay put.
        assert!(stamped.contains("postcard = { version = \"0.1.0\""));
        assert_eq!(workspace_version(&stamped).expect("v"), "0.1.0-edge.7");
    }

    #[test]
    fn stamp_fails_when_an_internal_dependency_has_no_version() {
        let unversioned = MANIFEST.replace(
            "relvar-core = { path = \"relvar-core\", version = \"0.1.0\" }",
            "relvar-core = { path = \"relvar-core\" }",
        );
        let err = stamp_manifest(&unversioned, "0.1.0-edge.7").expect_err("must fail");
        assert!(err.to_string().contains("relvar-core"), "{err}");
    }

    #[test]
    fn stamp_fails_when_an_internal_dependency_is_missing() {
        let missing = MANIFEST.replace(
            "relvar-storage = { path = \"relvar-storage\", version = \"0.1.0\", default-features = false }\n",
            "",
        );
        let err = stamp_manifest(&missing, "0.1.0-edge.7").expect_err("must fail");
        assert!(err.to_string().contains("relvar-storage"), "{err}");
    }

    #[test]
    fn the_real_manifest_can_be_stamped() {
        let root = smop::path::workspace_root().expect("workspace root");
        let manifest = fs::read_string(root.join("Cargo.toml")).expect("manifest");
        let base = workspace_version(&manifest).expect("version");
        let version = edge_version(&base, 1);
        let stamped = stamp_manifest(&manifest, &version).expect("stamp");
        assert_eq!(workspace_version(&stamped).expect("v"), version);
    }

    #[test]
    fn steps_package_every_crate_then_build_docs() {
        let lines: Vec<String> = steps().iter().map(ToString::to_string).collect();
        assert_eq!(
            lines,
            [
                "cargo package --workspace --exclude xtask --allow-dirty",
                "cargo doc --no-deps --all-features --workspace --exclude xtask",
            ]
        );
    }

    #[test]
    fn crate_file_is_where_cargo_package_writes_it() {
        assert_eq!(
            build(None).crate_file(Path::new("/t"), "relvar-core"),
            Path::new("/t/package/relvar-core-0.1.0-edge.7.crate")
        );
    }

    #[test]
    fn log_range_starts_after_the_previous_release() {
        assert_eq!(
            build(Some("abc")).log_range(),
            format!("abc..{}", build(None).sha)
        );
        assert_eq!(build(None).log_range(), build(None).sha);
    }

    #[test]
    fn notes_explain_the_channel_and_list_commits() {
        let commits = vec!["Add thing (abc1234)".to_owned()];
        let text = notes(&build(Some("abc")), "o/r", &commits);
        assert!(text.contains("`0123456789ab`"), "{text}");
        assert!(text.contains("`0.1.0-edge.7`"), "{text}");
        assert!(
            text.contains("git = \"https://github.com/o/r\", tag = \"edge\""),
            "{text}"
        );
        assert!(text.contains("Nothing is published to crates.io"), "{text}");
        assert!(
            text.contains("## Changes since the previous edge release"),
            "{text}"
        );
        assert!(text.ends_with("- Add thing (abc1234)\n"), "{text}");
    }

    #[test]
    fn first_release_notes_cap_the_commit_list() {
        let text = notes(&build(None), "o/r", &[]);
        assert!(
            text.contains("## Latest changes (up to 50 commits)"),
            "{text}"
        );
        assert!(text.ends_with("No new commits.\n"), "{text}");
    }
}
