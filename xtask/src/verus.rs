//! `cargo xtask verus`: checks the Verus proofs in `verify/verus/` against
//! one pinned Verus release, downloading it on first use.

use std::path::{Path, PathBuf};

use smop::anyhow::bail;
use smop::{Context, Result, env, fs, re};

use crate::step::Step;

/// The pinned weekly Verus release (its GitHub tag). Bump deliberately:
/// vstd's API moves. `VERUS_RELEASE` overrides it.
pub const RELEASE: &str = "release/0.2026.11.02.8bf68ee";

/// The Rust toolchain [`RELEASE`] requires (its `rust-toolchain.toml`).
/// `VERUS_RUST_TOOLCHAIN` overrides it.
pub const RUST_TOOLCHAIN: &str = "1.99.1";

/// Constructs that make Verus trust a claim instead of proving it. Every
/// theorem in `verify/verus` must be proved; vstd's own axioms are the only
/// trusted base.
pub const ESCAPE_HATCH: &str = r"\bassume\s*\(|\badmit\s*\(|external_body|verifier::external|\baxiom\b|#\[verifier::truncate\]";

/// One escape hatch found in a proof file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hatch {
    /// The file it is in.
    pub file: PathBuf,
    /// Its 1-based line number.
    pub line: usize,
    /// The whole line.
    pub text: String,
}

/// Finds every [`ESCAPE_HATCH`] line in `source`.
///
/// # Errors
///
/// Returns an error only if the pattern fails to compile.
pub fn find_hatches(file: &Path, source: &str) -> Result<Vec<Hatch>> {
    let pattern = re::Regex::new(ESCAPE_HATCH).context("compiling the escape-hatch pattern")?;
    Ok(source
        .lines()
        .enumerate()
        .filter(|(_, text)| pattern.is_match(text))
        .map(|(i, text)| Hatch {
            file: file.to_path_buf(),
            line: i + 1,
            text: text.to_owned(),
        })
        .collect())
}

/// Fails if any `.rs` file directly in `dir` has an escape hatch.
///
/// # Errors
///
/// Returns an error naming every hatch, or if a file cannot be read.
pub fn scan(dir: &Path) -> Result<()> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("listing {}", dir.display()))?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<_>>()
        .with_context(|| format!("listing {}", dir.display()))?;
    files.retain(|p| p.extension().is_some_and(|ext| ext == "rs"));
    files.sort();
    if files.is_empty() {
        bail!("no proof files in {}", dir.display());
    }

    let mut hatches = Vec::new();
    for file in &files {
        hatches.extend(find_hatches(file, &fs::read_string(file)?)?);
    }
    if hatches.is_empty() {
        println!("no trusted escape hatches in {} proof files", files.len());
        return Ok(());
    }
    for h in &hatches {
        // GitHub renders this as an annotation; elsewhere it is a plain line.
        println!(
            "::error file={},line={}::trusted escape hatch: {}",
            h.file.display(),
            h.line,
            h.text.trim()
        );
    }
    bail!(
        "{} trusted escape hatch(es) found in {}",
        hatches.len(),
        dir.display()
    )
}

/// The release asset's platform name, e.g. `x86-linux`.
///
/// # Errors
///
/// Returns an error on a platform Verus ships no binary for.
pub fn platform(os: &str, arch: &str) -> Result<&'static str> {
    Ok(match (os, arch) {
        ("linux", "x86_64") => "x86-linux",
        ("windows", "x86_64") => "x86-win",
        ("macos", "x86_64") => "x86-macos",
        ("macos", "aarch64") => "arm64-macos",
        _ => bail!("Verus ships no binary for {arch}-{os}; set VERUS to a local verus binary"),
    })
}

/// The version part of a release tag: `release/0.2026.11.02.8bf68ee` gives
/// `0.2026.11.02.8bf68ee`.
pub fn version(release: &str) -> &str {
    release.rsplit('/').next().unwrap_or(release)
}

/// The download URL of `release`'s zip for `platform`. The `/` in the tag is
/// percent-encoded, as GitHub's release download path needs.
pub fn download_url(release: &str, platform: &str) -> String {
    format!(
        "https://github.com/verus-lang/verus/releases/download/{}/verus-{}-{platform}.zip",
        release.replace('/', "%2F"),
        version(release),
    )
}

/// Where a downloaded release lives: `target/verus/<version>`, so `cargo
/// clean` drops it and each pin gets its own copy.
pub fn cache_dir(target_dir: &Path, release: &str) -> PathBuf {
    target_dir.join("verus").join(version(release))
}

/// The `verus` binary inside an extracted release.
pub fn binary(cache: &Path, platform: &str) -> PathBuf {
    let name = if platform.ends_with("-win") {
        "verus.exe"
    } else {
        "verus"
    };
    cache.join(format!("verus-{platform}")).join(name)
}

/// The settings a run uses: the pins unless overridden from the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// The release tag.
    pub release: String,
    /// The Rust toolchain that release needs.
    pub toolchain: String,
    /// A `verus` binary to use instead of downloading one.
    pub local_binary: Option<PathBuf>,
}

impl Config {
    /// Reads `VERUS_RELEASE`, `VERUS_RUST_TOOLCHAIN` and `VERUS`.
    ///
    /// # Errors
    ///
    /// Returns an error if a variable is set but not valid UTF-8.
    pub fn from_env() -> Result<Self> {
        Ok(Self {
            release: env::var_or("VERUS_RELEASE", RELEASE.to_owned())?,
            toolchain: env::var_or("VERUS_RUST_TOOLCHAIN", RUST_TOOLCHAIN.to_owned())?,
            local_binary: env::var_opt::<PathBuf>("VERUS")?,
        })
    }
}

/// Downloads and extracts the release unless it is already in `cache`.
/// Returns the `verus` binary.
fn install(release: &str, platform: &str, cache: &Path) -> Result<PathBuf> {
    let verus = binary(cache, platform);
    if verus.is_file() {
        return Ok(verus);
    }
    fs::create_dir_all(cache)?;
    let zip = cache.join("verus.zip");
    // curl ships with Linux, macOS and Windows 10+ runners and honours the
    // proxy settings of locked-down sandboxes.
    let zip_arg = zip.to_string_lossy();
    let url = download_url(release, platform);
    Step::new(
        "curl",
        &[
            "--fail",
            "--location",
            "--silent",
            "--show-error",
            "--retry",
            "3",
            "--output",
            &zip_arg,
            &url,
        ],
    )
    .run(cache)?;
    unzip(&zip, cache)?;
    fs::remove(&zip)?;
    if !verus.is_file() {
        bail!("{url} has no {}", verus.display());
    }
    Ok(verus)
}

/// Extracts `zip` into `dest` with the platform's own tool: `unzip` keeps
/// the Unix modes that make `verus`, `rust_verify` and `z3` executable, and
/// Windows' bundled `tar` (bsdtar) reads zip files.
fn unzip(zip: &Path, dest: &Path) -> Result<()> {
    let zip = zip.to_string_lossy();
    let step = if cfg!(windows) {
        Step::new("tar", &["-xf", &zip])
    } else {
        Step::new("unzip", &["-q", "-o", &zip])
    };
    step.run(dest)
}

/// The commands that check the proofs with `verus`.
pub fn verify_steps(verus: &Path, toolchain: &str) -> Vec<Step> {
    let verus = verus.to_string_lossy();
    vec![
        Step::new(
            "rustup",
            &["toolchain", "install", toolchain, "--profile", "minimal"],
        ),
        Step::new(verus.as_ref(), &["--version"]),
        Step::new(
            verus.as_ref(),
            &[
                "--crate-type=lib",
                "verify/verus/lib.rs",
                "--multiple-errors",
                "50",
                "--expand-errors",
            ],
        ),
    ]
}

/// Scans for escape hatches, then installs Verus if needed and verifies.
///
/// # Errors
///
/// Returns an error if the scan finds a hatch, the download fails, or a
/// proof does not verify.
pub fn run(root: &Path, target_dir: &Path, dry_run: bool) -> Result<()> {
    scan(&root.join("verify").join("verus"))?;
    let config = Config::from_env()?;
    let verus = if let Some(local) = config.local_binary {
        local
    } else {
        let platform = platform(std::env::consts::OS, std::env::consts::ARCH)?;
        let cache = cache_dir(target_dir, &config.release);
        if dry_run {
            println!(
                "download {} into {}",
                download_url(&config.release, platform),
                cache.display()
            );
            binary(&cache, platform)
        } else {
            install(&config.release, platform, &cache)?
        }
    };
    crate::step::run_all(&verify_steps(&verus, &config.toolchain), root, dry_run)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hatches(source: &str) -> Vec<usize> {
        find_hatches(Path::new("p.rs"), source)
            .expect("pattern compiles")
            .into_iter()
            .map(|h| h.line)
            .collect()
    }

    #[test]
    fn every_escape_hatch_is_found() {
        for line in [
            "    assume(x > 0);",
            "    admit();",
            "#[verifier::external_body]",
            "#[verifier::external]",
            "pub axiom fn a();",
            "#[verifier::truncate]",
            "assume (x)",
        ] {
            assert_eq!(hatches(line), [1], "{line}");
        }
    }

    #[test]
    fn ordinary_proof_text_is_not_a_hatch() {
        let source = "proof fn lemma(x: int)\n    requires x > 0,\n    ensures x >= 1,\n{\n    // we never assume anything\n    assert(x >= 1);\n}\nfn assumed(x: u8) {}\nlet axioms_used = 0;";
        assert_eq!(hatches(source), Vec::<usize>::new());
    }

    #[test]
    fn hatches_report_their_line_numbers() {
        assert_eq!(hatches("ok\nadmit();\nok\nassume(false);"), [2, 4]);
    }

    #[test]
    fn scan_fails_on_a_hatch_and_passes_on_clean_proofs() {
        let dir = fs::temp_dir().expect("temp dir");
        fs::write_string(dir.path().join("a.rs"), "proof fn p() {}\n").expect("write");
        scan(dir.path()).expect("clean proofs pass");
        fs::write_string(dir.path().join("b.rs"), "proof fn q() { admit(); }\n").expect("write");
        let err = scan(dir.path()).expect_err("a hatch fails the scan");
        assert!(err.to_string().contains("1 trusted escape hatch"), "{err}");
    }

    #[test]
    fn scan_refuses_an_empty_proof_directory() {
        let dir = fs::temp_dir().expect("temp dir");
        assert!(scan(dir.path()).is_err());
    }

    #[test]
    fn the_repository_proofs_have_no_hatches() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        scan(&root.join("verify").join("verus")).expect("verify/verus is hatch-free");
    }

    #[test]
    fn platforms_map_to_release_asset_names() {
        assert_eq!(platform("linux", "x86_64").expect("linux"), "x86-linux");
        assert_eq!(platform("windows", "x86_64").expect("windows"), "x86-win");
        assert_eq!(
            platform("macos", "aarch64").expect("mac arm"),
            "arm64-macos"
        );
        assert_eq!(platform("macos", "x86_64").expect("mac intel"), "x86-macos");
        assert!(platform("linux", "aarch64").is_err());
    }

    #[test]
    fn download_url_encodes_the_tag() {
        assert_eq!(
            download_url(RELEASE, "x86-linux"),
            "https://github.com/verus-lang/verus/releases/download/release%2F0.2026.11.02.8bf68ee/verus-0.2026.11.02.8bf68ee-x86-linux.zip"
        );
    }

    #[test]
    fn binary_lives_in_the_versioned_cache() {
        let cache = cache_dir(Path::new("target"), RELEASE);
        assert_eq!(cache, Path::new("target/verus/0.2026.11.02.8bf68ee"));
        assert_eq!(
            binary(&cache, "x86-linux"),
            cache.join("verus-x86-linux/verus")
        );
        assert_eq!(
            binary(&cache, "x86-win"),
            cache.join("verus-x86-win/verus.exe")
        );
    }

    #[test]
    fn verify_steps_match_the_old_workflow() {
        let lines: Vec<String> = verify_steps(Path::new("/v/verus"), RUST_TOOLCHAIN)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            lines,
            [
                "rustup toolchain install 1.99.1 --profile minimal",
                "/v/verus --version",
                "/v/verus --crate-type=lib verify/verus/lib.rs --multiple-errors 50 --expand-errors",
            ]
        );
    }
}
