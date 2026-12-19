# Contributing to acp-cassette

## Prerequisites

- [Rust](https://rustup.rs) — toolchain pinned in `rust-toolchain.toml`
- [Just](https://github.com/casey/just)
- [Gitleaks](https://github.com/gitleaks/gitleaks)

## Setup

```bash
git clone <repo-url> && cd acp-cassette
just setup
```

## Naming convention

Two different conventions, depending on what you're naming:

- **Branch names** → conventional-commits prefixes: `feat/`, `fix/`, `chore/`, `docs/`, `refactor/`. Example: `feat/add-rate-limiter`.
- **Commit messages, PR titles, issue titles, GitHub workflow `name:` fields** → [gitmoji](https://gitmoji.dev/), format `<emoji> <Sentence case description>`. Example: `✨ Add rate limiter`.

`feat:` / `fix:` prefixes are **only** for branch names — never in commit or PR titles.

Common picks:

- 🐛 Bug fix
- ✨ New feature
- 🔧 Configuration changes
- 📝 Documentation
- ♻️ Refactor
- ✅ Tests
- 🚀 Perf
- 🔒 Security
- 🎨 Style
- 🚧 WIP
- 🔥 Remove

## Atomic commits

One logical change per commit. If the message needs "and" to describe what it does, it's two commits.

## Pull request format

PRs use `.github/PULL_REQUEST_TEMPLATE.md`. Body needs `## Summary` and `## Test plan`; `## Out of scope` is optional.

## Quality

- `just check` must pass before push (enforced by lefthook)
- PRs require the Quality workflow to pass

## Secret scanning

The pre-push hook runs `gitleaks` over the remote's default branch through
`HEAD` (`origin/<default>..HEAD`, resolved at run time). That covers the
ordinary case of pushing the current branch, but it is not the range git hands
the hook: pushing some other branch, or a tag, scans the wrong commits.

Backstopping it, `.github/workflows/secrets.yml` sweeps the full history weekly.
That is what actually covers the gaps above, plus a push that skipped the hook
outright (`--no-verify`) — found up to a week later, but found.
