//! Stamps the binary with the package version plus the git commit it was
//! built from, e.g. `0.2.1+cf6a3cd` or `0.2.1+cf6a3cd-dirty`.
//!
//! `-dirty` means the working tree had uncommitted (or untracked) changes at
//! build time. A source tarball or Docker build without `.git` falls back to
//! the plain package version.

use std::path::Path;
use std::process::Command;

/// Run git in the package directory and return its trimmed stdout.
fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn main() {
    // Re-run when the commit, the index (dirty state), or the sources change.
    for path in [".git/HEAD", ".git/index", ".git/refs", "src", "Cargo.toml"] {
        if Path::new(path).exists() {
            println!("cargo:rerun-if-changed={path}");
        }
    }

    let pkg = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
    let commit = git(&["rev-parse", "--short=7", "HEAD"]);
    // `--no-optional-locks` keeps git from refreshing (rewriting) .git/index,
    // which would otherwise retrigger this script on the next build.
    let dirty = git(&[
        "--no-optional-locks",
        "status",
        "--porcelain",
        "--untracked-files=normal",
    ])
    .is_some_and(|out| !out.is_empty());

    let version = match (&commit, dirty) {
        (Some(sha), true) => format!("{pkg}+{sha}-dirty"),
        (Some(sha), false) => format!("{pkg}+{sha}"),
        (None, _) => pkg,
    };

    println!("cargo:rustc-env=TELEPI_VERSION={version}");
    println!(
        "cargo:rustc-env=TELEPI_COMMIT={}",
        commit.as_deref().unwrap_or("unknown")
    );
    println!("cargo:rustc-env=TELEPI_DIRTY={}", u8::from(dirty));
}
