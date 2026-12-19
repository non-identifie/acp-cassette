# acp-cassette

Record and replay Agent Client Protocol sessions over stdio

See [CONTRIBUTING.md](./CONTRIBUTING.md) for conventions (branch naming, commit/PR titles, atomic commits, quality checks).

## Stack

Rust (edition 2024) · Cargo · Clippy · rustfmt · cargo-deny · lefthook

## Commands

Run `just` to list all commands. Key ones: `just check`, `just dev`.

## Conventions

- `just check` must pass before committing.
- `clippy --all-targets -- -D warnings` is the bar; don't silence with `#[allow(...)]` without a comment explaining why.
- Push errors up with `?` and `thiserror` / `anyhow` — no `unwrap()` / `expect()` in library code.

### Commit scope mapping

- `docs/tape-format.md` → `(tape)`
- `src/main.rs`, `src/lib.rs`, `src/cli.rs` wiring a module in fold into that
  module's scope; alone they take none
- Omit: `docs/decisions.md`
