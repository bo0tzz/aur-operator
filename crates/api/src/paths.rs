//! The HTTP paths hosts use. They share [`HOST_PREFIX`], so the public route
//! needs only that prefix; the builders' upload API stays outside it.

pub const HOST_PREFIX: &str = "/pacman";
/// The repo for profile `P` and arch `A` is under `{REPO}/P/A/`.
pub const REPO: &str = "/pacman/repo";
pub const KEY: &str = "/pacman/repo/key.asc";
pub const SETUP: &str = "/pacman/setup";
/// Intake takes a host's report at `{REPORTS}/{host}`.
pub const REPORTS: &str = "/pacman/reports";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_paths_share_the_prefix() {
        for path in [REPO, KEY, SETUP, REPORTS] {
            assert!(path.starts_with(&format!("{HOST_PREFIX}/")), "{path}");
        }
        assert_eq!(KEY, format!("{REPO}/key.asc"));
    }
}
