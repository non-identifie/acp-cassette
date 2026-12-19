//! Injects `ACP_CASSETTE_BUILD_SHA` at compile time: from the packaged crate's
//! `.cargo_vcs_info.json`, else from `git rev-parse --short HEAD` when the crate
//! is its own repository's root. Neither (a bare tarball) leaves it unset and
//! `version::compose` falls back to `(dev)`.

use std::fs;
use std::path::Path;
use std::process::Command;

#[allow(dead_code, reason = "build.rs only calls `packaged_sha`")]
#[path = "src/version.rs"]
mod version;

const VCS_INFO: &str = ".cargo_vcs_info.json";

fn git_stdout(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout)
        .ok()
        .map(|s| s.trim().to_string())
}

// why: a registry source under `~/.cargo` can sit inside an enclosing repo
// (a dotfiles checkout of `$HOME`), whose HEAD names some other commit.
fn is_own_repo_root() -> bool {
    let Some(toplevel) = git_stdout(&["rev-parse", "--show-toplevel"]) else {
        return false;
    };
    match (fs::canonicalize(toplevel), fs::canonicalize(".")) {
        (Ok(toplevel), Ok(crate_root)) => toplevel == crate_root,
        _ => false,
    }
}

fn watch_head() {
    // why: `--git-path` resolves HEAD to the worktree-local dir and a branch
    // ref to the *common* dir, which a hand-concatenated `--git-dir` gets
    // wrong in a worktree. A packed branch ref has no file at that path, so
    // `packed-refs` is watched instead — and a commit on an already-packed
    // branch writes a loose ref without touching `packed-refs`, so the reflog
    // (`logs/HEAD`, appended on every HEAD move) closes that gap.
    if let Some(head_path) = git_stdout(&["rev-parse", "--git-path", "HEAD"]) {
        println!("cargo:rerun-if-changed={head_path}");
    }
    if let Some(reflog_path) = git_stdout(&["rev-parse", "--git-path", "logs/HEAD"])
        && Path::new(&reflog_path).exists()
    {
        println!("cargo:rerun-if-changed={reflog_path}");
    }
    if let Some(branch_ref) = git_stdout(&["symbolic-ref", "-q", "HEAD"])
        && let Some(ref_path) = git_stdout(&["rev-parse", "--git-path", &branch_ref])
    {
        if Path::new(&ref_path).exists() {
            println!("cargo:rerun-if-changed={ref_path}");
        } else if let Some(packed) = git_stdout(&["rev-parse", "--git-path", "packed-refs"]) {
            println!("cargo:rerun-if-changed={packed}");
        }
    }
}

fn checkout_sha() -> Option<String> {
    if !is_own_repo_root() {
        return None;
    }
    watch_head();
    git_stdout(&["rev-parse", "--short", "HEAD"])
}

fn main() {
    let sha = match fs::read_to_string(VCS_INFO) {
        Ok(vcs_info) => {
            println!("cargo:rerun-if-changed={VCS_INFO}");
            version::packaged_sha(&vcs_info)
        }
        Err(_) => checkout_sha(),
    };
    if let Some(sha) = sha {
        println!("cargo:rustc-env=ACP_CASSETTE_BUILD_SHA={sha}");
    }
}
