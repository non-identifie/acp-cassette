//! Build provenance for `--version`: `0.1.0 (a01d377)`. `just sync` parses the
//! sha to decide whether the installed binary matches the checkout's `HEAD`.

/// Set by `build.rs` from `.cargo_vcs_info.json` or `git rev-parse --short
/// HEAD`; `None` for a source with neither.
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

const SHORT_SHA_LEN: usize = 7;

/// The short sha `git.sha1` names in a packaged crate's `.cargo_vcs_info.json`.
/// Hand-scanned rather than parsed: `build.rs` includes this file and has no
/// dependencies.
pub fn packaged_sha(vcs_info_json: &str) -> Option<String> {
    let after_key = &vcs_info_json[vcs_info_json.find("\"sha1\"")? + "\"sha1\"".len()..];
    let value = after_key
        .trim_start()
        .strip_prefix(':')?
        .trim_start()
        .strip_prefix('"')?;
    let sha = &value[..value.find('"')?];
    let is_full_sha = sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit());
    is_full_sha.then(|| sha[..SHORT_SHA_LEN].to_string())
}

#[cfg(test)]
mod tests {
    use super::{compose, packaged_sha};

    #[test]
    fn stamped_build_carries_its_sha() {
        assert_eq!(compose("0.1.0", Some("a01d377")), "0.1.0 (a01d377)");
    }

    #[test]
    fn packaged_crate_names_its_commit() {
        let vcs_info = r#"{
  "git": {
    "sha1": "da257a8f0a5b55d5783d7ef4abe0f0e2a25de70e"
  },
  "path_in_vcs": ""
}"#;
        let sha = packaged_sha(vcs_info);
        assert_eq!(sha.as_deref(), Some("da257a8"));
        assert_eq!(compose("0.1.0", sha.as_deref()), "0.1.0 (da257a8)");
    }

    #[test]
    fn packaged_crate_tolerates_compact_json_and_a_dirty_flag() {
        let vcs_info = r#"{"git":{"sha1":"0123456789abcdef0123456789abcdef01234567","dirty":true},"path_in_vcs":""}"#;
        assert_eq!(packaged_sha(vcs_info).as_deref(), Some("0123456"));
    }

    #[test]
    fn malformed_vcs_info_stamps_nothing() {
        for vcs_info in [
            "",
            "{}",
            r#"{"git":{"sha1":""}}"#,
            r#"{"git":{"sha1":"not-a-sha"}}"#,
            r#"{"git":{"sha1":"da257a8"}}"#,
        ] {
            assert_eq!(packaged_sha(vcs_info), None, "{vcs_info}");
        }
    }

    #[test]
    fn unstamped_build_reads_as_dev() {
        assert_eq!(compose("0.1.0", None), "0.1.0 (dev)");
    }
}
