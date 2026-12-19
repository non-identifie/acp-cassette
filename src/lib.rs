//! Record and replay Agent Client Protocol sessions over stdio.
//!
//! One tape format, four verbs: `record` wraps a real agent and tees the wire
//! to a tape, `play` serves the tape back as an agent, `serve` offers directories
//! of tapes as one agent's models, `import` converts a vendor log into a tape. The format is specified in `docs/tape-format.md`.

pub mod import;
pub mod play;
pub mod record;
pub mod redact;
pub mod serve;
pub mod tape;
pub mod version;
