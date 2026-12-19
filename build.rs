//! Injects `ACP_CASSETTE_BUILD_SHA` at compile time from `git rev-parse
//! --short HEAD`. Absent `.git` (a source tarball) the env var is never set and
//! `version::compose` falls back to `(dev)`.

use std::path::Path;
use std::process::Command;

fn git_stdout(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout)
        .ok()
        .map(|s| s.trim().to_string())
}

fn main() {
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

    if let Some(sha) = git_stdout(&["rev-parse", "--short", "HEAD"]) {
        println!("cargo:rustc-env=ACP_CASSETTE_BUILD_SHA={sha}");
    }
}
