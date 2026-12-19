//! Build provenance for `--version`: `0.1.0 (a01d377)`. `just sync` parses the
//! sha to decide whether the installed binary matches the checkout's `HEAD`.

/// Set by `build.rs` from `git rev-parse --short HEAD`; `None` for a checkout
/// with no `.git`.
const BUILD_SHA: Option<&str> = option_env!("ACP_CASSETTE_BUILD_SHA");

pub fn compose(version: &str, sha: Option<&str>) -> String {
    match sha {
        Some(sha) => format!("{version} ({sha})"),
        None => format!("{version} (dev)"),
    }
}

/// The part after clap's own `acp-cassette ` prefix on the `--version` line.
pub fn version_line() -> String {
    compose(env!("CARGO_PKG_VERSION"), BUILD_SHA)
}

#[cfg(test)]
mod tests {
    use super::compose;

    #[test]
    fn stamped_build_carries_its_sha() {
        assert_eq!(compose("0.1.0", Some("a01d377")), "0.1.0 (a01d377)");
    }

    #[test]
    fn unstamped_build_reads_as_dev() {
        assert_eq!(compose("0.1.0", None), "0.1.0 (dev)");
    }
}
