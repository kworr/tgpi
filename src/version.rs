//! Build stamping: the package version plus the git commit the binary was
//! built from. Values come from `build.rs`, so they describe the exact tree
//! this binary was compiled from.

/// Full version string, e.g. `0.2.1+cf6a3cd` or `0.2.1+cf6a3cd-dirty`.
pub const VERSION: &str = env!("TELEPI_VERSION");

/// Short git commit, or `unknown` when built without git metadata.
pub const COMMIT: &str = env!("TELEPI_COMMIT");

/// True when the working tree had uncommitted changes at build time.
pub const DIRTY: bool = env!("TELEPI_DIRTY").as_bytes()[0] == b'1';

#[cfg(test)]
mod tests {
    #[test]
    fn version_starts_with_package_version() {
        assert!(super::VERSION.starts_with(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn dirty_matches_version_suffix() {
        assert_eq!(super::DIRTY, super::VERSION.ends_with("-dirty"));
    }
}
