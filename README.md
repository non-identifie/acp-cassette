# ACP Cassette

[![CI](https://github.com/non-identifie/acp-cassette/actions/workflows/ci.yml/badge.svg)](https://github.com/non-identifie/acp-cassette/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/acp-cassette)](https://crates.io/crates/acp-cassette)
[![docs.rs](https://img.shields.io/docsrs/acp-cassette)](https://docs.rs/acp-cassette)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

Record and replay [Agent Client Protocol][acp] sessions over stdio.

Record a real ACP session once, then play it back as a fake agent — at recorded
pace, at a multiple of it, or fanned out across many sessions at once. It is
protocol-scoped, not client-scoped: it speaks ACP over stdio in both directions
and knows nothing about the client on the other end, so it serves any ACP
client without a code change in it.

[acp]: https://agentclientprotocol.com

## Install

```bash
cargo install acp-cassette
```

## Verbs

| verb | what it does |
|---|---|
| `record` | a transparent stdio wrapper around a real ACP agent, teeing traffic to a tape |
| `play` | the tape back as an ACP agent, paced, scalable, fannable |
| `serve` | directories of tapes as one ACP agent, each tape a model the next prompt plays |
| `import` | a vendor conversation log (Claude Code first) to a tape, lossily and explicitly so |

```bash
# record: interpose the wrapper wherever a client spawns its agent command
acp-cassette record -o tape.jsonl -- npx -y @agentclientprotocol/claude-agent-acp@0.79.0

# play: substitute the tape for the agent
acp-cassette play tape.jsonl --scale 0.25

# serve: pick the tape from the client's model picker
acp-cassette serve tapes/streaming tapes/catalog

# import: a Claude Code session log to a tape (lossy, and the tape says so)
acp-cassette import ~/.claude/projects/<project>/<session>.jsonl -o tape.jsonl
```

`record` scrubs the tape as it writes it — credential-shaped keys, e-mail
addresses, JWTs, key formats, the home directory — and names the armed rules in
the header; `--redact-key GLOB` and `--redact-regex LABEL=PATTERN` add rules,
`--no-default-redactions` drops the built-in set. The wire itself is never
touched.

`play` reproduces the recorded gaps by default: `--scale 0.25` plays four
times faster, `--cap-ms` bounds any one pause (default 5000), `--pace none`
drops pacing. A recorded `session/request_permission` is re-issued and blocks
on the client's real answer. A tape recorded at one protocol version refuses a
client that negotiates another. `--require-chunking recorded` refuses a tape
whose fidelity block cannot back a streaming test; `--strict` turns a prompt
or method the tape does not hold into an error instead of a stderr note.
Several players against one tape need no coordination — each mints its own
session id. One long-lived player also serves a client that opens many
sessions on it: each `session/new` gets its own run through the tape, side by
side with the others, and a prompt past the end of the tape replays the
recorded turn again. `--autoplay` answers a session's first prompt with the
whole recording instead: each later recorded prompt is sent as a
`user_message_chunk` and its turn plays straight after, in one prompt turn
that a `session/cancel` ends.

`import` converts a Claude Code session log — one row per complete block, so
chunk cadence is not in the source — into a tape whose header says
`chunking: synthesized` and `permissions: absent`: each text block is split
and spread across the measured gap to the next row, tool uses and results
become ACP tool calls, thinking becomes `agent_thought_chunk`. Rows the
importer does not understand are skipped by kind and counted in the summary
line, never dropped silently. Good for load and end-to-end coverage; refused
by `play --require-chunking recorded`.

The tape format is specified in [docs/tape-format.md](docs/tape-format.md);
the calls made while building are in [docs/decisions.md](docs/decisions.md).

## Lineage

The tape model is a deliberate port of [cheneeheng/mcp-cassette][mcpc]'s
cassette — field names included — so that anyone testing an MCP server and an
ACP agent carries one mental model instead of two. mcp-cassette settled the
decisions this needs (a monotonic `t_offset_ms`, `PaceConfig{scale, cap_ms}`, a
`protocol_version` pin, redaction at record time, recording as a wrapper
process) and settled them well. acp-cassette is a reimplementation from reading
it, not a port of its code. The two formats evolve independently: a tape is
not an mcp-cassette cassette, and neither tool reads the other's files.

[mcpc]: https://github.com/cheneeheng/mcp-cassette

## Development

```bash
just setup    # fetch deps + install git hooks
just check    # fmt, clippy -D warnings, tests, cargo-deny, markdown lint
```

See `Justfile` for the full list (`just --list`).

## License

[MIT](LICENSE)
