# Decisions

Append-only. One entry per structural choice that is hard to reverse and
surprising without context; routine picks do not belong here. The design this
repo implements, and the choices made before the repo existed, are in the
project's design record (record-replay design + decision log); entries here are
the ones made while building.

## 2026-09-25 — Header on line 1 of the same file, not a sidecar

**Decision:** a tape is one newline-delimited file whose first line is the
header and whose later lines are messages.

**Why:** mcp-cassette holds a cassette as a single JSON document, which is
written once at the end. A recorder that buffers a whole session to write it
at the end loses everything when the agent is killed, and the sessions worth
recording are the ones that go wrong. Newline-delimited lets the recorder
append one flushed line per message; the header then has to be first because
it is the only part known before the first message.

**How to apply:** everything a reader needs to decide whether to continue is
on line 1. A field that is only known at the end of a session (which rules
fired, how many messages) goes on the messages themselves, never on the
header — `redacted_by` is per message for exactly this reason.

## 2026-09-25 — Header is written when `initialize` completes

**Decision:** the recorder buffers messages until the agent's `initialize`
response arrives, writes the header, then streams. If the session ends before
that, the header carries the version the client *asked* for, and a session
with no `initialize` at all writes no tape.

**Why:** `protocol_version` is the version the agent answered, and the header
is line 1. Writing the header first would leave the field either wrong (the
client's request, not the negotiated answer) or absent, and absence is what
the format forbids. The buffer is two or three messages long in practice.

## 2026-09-25 — `play` speaks JSON-RPC directly, not the SDK's `Agent` trait

**Decision:** the player reads and writes wire lines through the tape types,
using the SDK for `ProtocolVersion` and nothing structural.

**Why:** implementing the SDK's `Agent` trait would mean deserializing each
recorded payload into the SDK's typed model to hand it to the connection,
which is the re-encoding the design forbids: any field the SDK version does
not know is dropped on the way through, and the recording is silently
narrowed to what the tool was compiled against. Emitting the recorded bytes
keeps the tape faithful whatever the agent invented.

**How to apply:** the player edits a payload only to route it — the live
request id on a response, the live session id — and otherwise emits it as
recorded.

## 2026-09-25 — A method the tape does not expect skips ahead before it plays anyway

**Decision:** when the live client's request method differs from the recorded
one at the cursor, the player first looks for a later recorded request with
the live method and, finding one, skips to it, dropping the agent traffic in
between. Only when no later match exists does it play the next recorded turn
regardless. Both cases are reported on stderr; both are refusals under
`--strict`.

**Why:** the design says a mismatch plays the next recorded turn anyway, and
that is right for a *prompt* that differs. For a *method* it is the wrong
default: the fixture was recorded by a client that sent `session/set_mode`
before its prompt, and comb does not, so a literal reading would answer
comb's `session/prompt` with the recorded `set_mode` result and then wait for
a prompt that never comes. Skipping ahead lets one tape serve clients whose
setup chatter differs, which is most of them.

**How to apply:** matching is by order and method only; params are never
matched, and a prompt's content is compared only to report. A tape is a
recording, not a table of answers.

## 2026-09-25 — `play` mints a fresh session id unless told otherwise

**Decision:** on the recorded `session/new` response the player substitutes a
fresh id and rewrites every later `sessionId` that carried the recorded one.
`--keep-session-id` replays the recorded id verbatim.

**Why:** fan-out — twelve players against one tape — is a property of the
design rather than a feature, but only if twelve players do not all announce
the same session id to one client. Rewriting a routing field is inside the
semi-opaque line; nothing else in the payload is touched.

## 2026-11-25 — `serve` mints tool call ids per turn

**Decision:** every turn `serve` plays has a fresh id, appended to each
recorded `toolCallId` the turn sends. Three paths
are rewritten, whatever the method: `params.update.toolCallId` (a call and its
updates), `params.toolCall.toolCallId` (a permission request) and
`params.toolCallId` (a request tied to a call, such as an elicitation).

**Why:** in `serve` a session outlives a tape, and the same tape can answer
several of its prompts. A client folds a tool call id it already knows into
the row it already has, so the second turn rewrote the first one's rows. A
tool call id is a routing field like the session id. The suffix needs no table:
a call, its updates and its requests carry the same recorded id, so they share
the live one.

**How to apply:** unlike the session id, a tool call id is matched by field and
not by value. A recorded id can be short enough (`a`, `call_1`) to equal
unrelated text, so `_meta`, `rawInput`, `content` and every other string stay
as recorded, including a reference to a call kept there, such as a terminal id
or a vendor's parent id. A non-string id is left alone.

## 2026-09-26 — `play` runs one cursor per live session

**Decision:** the tape splits at its first recorded `session/new`. The
preamble before it plays once per connection; every live `session/new` starts
its own track through the rest, and tracks run concurrently. Client requests
route to a track by `sessionId`, client responses by the id of the request
they answer, and each re-issued agent→client request goes out under a
connection-unique id. Past the end of its range, a track rewinds to the
recorded request with the live method; `initialize` never rewinds, and a
method the tape never holds is answered with `tape exhausted`.

**Why:** a client that hosts sessions keeps one adapter process for all of
them — comb does — so with one cursor the first session consumed the tape and
every later `session/new` was refused. Rewinding that one cursor was not
enough: a session parked on an unanswered permission held the cursor, and the
next session hung behind it. One player per session was the model the design
assumed; one player per client is the one clients actually run.

**How to apply:** a track is the tape's single recorded session replayed; the
tape does not need to hold more than one session for a player to serve many.
Matching within a track stays by order and method only.

## 2026-09-26 — `--autoplay` plays a whole session inside the first prompt turn

**Decision:** under `--autoplay`, a session's first live `session/prompt` is
answered with the rest of the script. Each later recorded prompt is emitted as
a `session/update` carrying `user_message_chunk` with the recorded content
blocks, its turn plays after it, and every recorded prompt response but the
last is dropped; the last answers the live prompt. Other recorded
client→agent traffic is skipped, recorded permission requests are still
re-issued and wait, and a `session/cancel` ends the turn as `cancelled`.

**Why:** a replay that starts on its own must run between turns or inside one.
An agent streaming with no prompt in flight is outside what ACP describes, and
clients drop it — comb drains idle updates for titles only. Inside the first
prompt turn everything is ordinary ACP, and `user_message_chunk` is the
protocol's own way for an agent to put a user message on the wire, which it
already uses to replay history on `session/load`
(<https://agentclientprotocol.com/protocol/session-setup>). How a client renders a user
message in the middle of a turn is the client's call.

**How to apply:** the live first prompt stands in for the recorded first one,
which is not relayed. The flag changes nothing until a session's first prompt,
so fan-out and per-session tracks are unchanged.
