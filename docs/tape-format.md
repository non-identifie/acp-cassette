# Tape format

A tape is the record of one ACP session as it crossed stdio: newline-delimited
JSON, a header on the first line, then one line per message in wire order. It
is `format_version` 1.

The model is a port of [mcp-cassette][mcpc]'s cassette, field names included,
so that a tape and a cassette are one mental model. Two things are new because
ACP is not MCP: `direction`, and the fidelity block.

[mcpc]: https://github.com/cheneeheng/mcp-cassette

## Header (line 1)

```json
{"format_version":1,"recorded_at":"2026-09-25T17:00:00Z","protocol_version":1,"agent":{"command":["npx","-y","@agentclientprotocol/claude-agent-acp@0.79.0"],"info":{"name":"@agentclientprotocol/claude-agent-acp","version":"0.79.0"}},"fidelity":{"chunking":"recorded","permissions":"recorded"},"redaction":{"rules":["key:*token*","email"]}}
```

| field | meaning |
|---|---|
| `format_version` | this document's version. A reader refuses a newer one rather than guessing |
| `recorded_at` | RFC 3339 wall-clock start; provenance only, never used for pacing |
| `protocol_version` | the version the agent answered at `initialize`. **A mismatch at replay is a refusal, not a warning**: ACP negotiates this at `initialize`, and a stream from one version served to a client expecting another looks plausible and is wrong |
| `agent.command` | the wrapped agent's argv; empty on an imported tape |
| `agent.info` | the `agentInfo` object from the `initialize` result, verbatim |
| `import` | present only on an imported tape: `{"importer":"claude-code","source":"<path>"}` |
| `fidelity` | what the tape actually contains — see below |
| `redaction.rules` | the rule ids armed at record time; which ones fired is on each message |

Unknown header fields are preserved on a round trip.

## Fidelity

A tape states what it contains, and a consumer that needs more than it has
must fail. The block is **required**: a tape without it is rejected at load,
because "this tape has no chunk timing" and "this stream had no chunking" must
not encode identically. An absent reading fails; it never passes.

| field | values | meaning |
|---|---|---|
| `chunking` | `recorded` | every `session/update` is on the tape at the instant it crossed the wire |
| | `synthesized` | whole messages were split and spread across a measured gap (the `import` path) |
| `permissions` | `recorded` | `session/request_permission` round trips are on the tape as they happened |
| | `absent` | the source had no permission round trip to record |

A test reproducing a streaming bug requires `chunking: recorded` and refuses
anything else (`play --require-chunking recorded`).

## Message (every later line)

```json
{"seq":3,"t_offset_ms":1842,"direction":"agent_to_client","kind":"notification","method":"session/update","payload":{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"…","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Hi"}}}}}
```

| field | meaning |
|---|---|
| `seq` | ordinal on the wire, dense from 0 |
| `t_offset_ms` | milliseconds from recorder start on a **monotonic** clock. Replay needs only the gap between two messages, and a wall clock can go backwards |
| `direction` | `client_to_agent` or `agent_to_client`. ACP's interesting traffic (`session/update`, `session/request_permission`) runs agent→client, so which way a message went is load-bearing, not derivable |
| `kind` | JSON-RPC shape, from two booleans — is `method` present, is `id` present: `request` (both), `notification` (method only), `response` (id only), `unclassified` (a JSON object with neither), `raw` (not a JSON object) |
| `method` | the JSON-RPC method, when present; copied, never interpreted |
| `msg_id` | the JSON-RPC id, when present; a string or a number |
| `payload` | the message verbatim — the decoded object, or the raw line for `kind: raw` |
| `redacted_by` | the ids of the redaction rules that changed this payload; omitted when none did |
| `exchange` | on a response, the `seq` of the request it answers. Ids are per sender, so the pairing is by id **and** direction: a response travelling agent→client answers the client→agent request with the same id |

Unknown message fields are preserved on a round trip.

## Semi-opaque payloads

`payload` is parsed enough to route (`method`, `id`, `sessionId`) and to
redact, and never re-encoded through a typed ACP model. A recorder that
understands every message it carries is one that drops the messages a newer
agent invented, which is the one failure that silently destroys what was being
captured. A method the tool has never heard of is recorded, replayed, and
survives a round trip unaltered.

## Append-only

The recorder writes the header once, then one flushed line per message. A
recorder killed at any point leaves a tape that loads: a final line without its
newline that fails to parse is read as a cut-off write and reported, not as
corruption. A *terminated* line that fails to parse is corruption and is an
error.

## Pacing at replay

Replay turns recorded gaps into sleeps:

```text
sleep = (msg.t_offset_ms - prev.t_offset_ms) × scale,  capped at cap_ms
```

`scale` is the speed knob (`0.25` replays four times faster); `none` drops
pacing for a structural test that does not care. `cap_ms` bounds any single
gap — a real session measured for the design carried a 507-second pause, and an
uncapped replay would faithfully hang for it.
