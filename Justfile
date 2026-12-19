# acp-cassette — development commands

set dotenv-load := true

default:
    @just --list

# ── Development ──────────────────────────────────────────────

# Install git hooks and pre-fetch deps
setup:
    cargo fetch
    lefthook install -r

# Run the binary with debug logs
dev *args:
    RUST_LOG=debug cargo run -- {{args}}

# ── Quality ──────────────────────────────────────────────────

check: lint-md fmt-check lint test audit zizmor

# Auto-fix formatting and clippy lints (the writing counterpart to check)
fix: fix-md
    cargo fmt --all
    cargo clippy --fix --allow-dirty --allow-staged --all-targets --all-features

fmt-check:
    cargo fmt --all --check

lint:
    cargo clippy --all-targets --all-features -- -D warnings

test:
    cargo test --all-features

# `mise exec` for the same reason as the Markdown recipes: CI's check job
# installs the tools mise.toml pins and nothing else.
audit:
    mise exec -- cargo deny check

# Audit the GitHub workflows
zizmor:
    mise exec -- zizmor --config .github/zizmor.yml .github/workflows/

# Re-record the real Claude fixture (needs a logged-in Claude and network)
record-fixture:
    cargo test --test claude_fixture -- --ignored record_the_claude_fixture

# Import the fifty newest Claude Code session logs on this machine and load every tape
import-corpus:
    cargo test --test import -- --ignored --nocapture fifty_real_logs_import_and_load

# ── Markdown (all stacks) ─────────────────────────────────────

# `mise exec` because hooks and CI don't activate mise. Path is `.`, not a glob:
# .rumdl.toml excludes don't apply to paths passed explicitly.

# Markdown lint (report only)
lint-md:
    mise exec -- rumdl check .

# Markdown auto-fix
fix-md:
    mise exec -- rumdl check --fix .

