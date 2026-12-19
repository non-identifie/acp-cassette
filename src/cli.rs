use std::path::PathBuf;

use acp_cassette::play::PaceMode;
use acp_cassette::tape::{Chunking, Permissions};
use clap::{Args, Parser, Subcommand};

#[derive(Parser, Debug)]
#[command(
    name = "acp-cassette",
    about = "Record and replay Agent Client Protocol sessions over stdio",
    version = acp_cassette::version::version_line()
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Wrap a real ACP agent on stdio and tee the wire traffic to a tape
    Record(RecordArgs),
    /// Play a tape back as an ACP agent on stdio
    Play(PlayArgs),
    /// Offer directories of tapes as one ACP agent, each tape a model
    Serve(ServeArgs),
    /// Convert a vendor conversation log into a tape
    Import(ImportArgs),
}

#[derive(Args, Debug)]
pub struct RecordArgs {
    /// Tape to write (newline-delimited JSON, appended as the session runs)
    #[arg(short, long, value_name = "TAPE")]
    pub output: PathBuf,

    #[command(flatten)]
    pub redaction: RedactionArgs,

    /// The real agent command, given after `--`
    #[arg(required = true, last = true, value_name = "AGENT")]
    pub agent: Vec<String>,
}

#[derive(Args, Debug, Clone)]
pub struct RedactionArgs {
    /// Redact every value under a key matching this glob (`*` wildcard,
    /// case-insensitive, `-` and `_` fold together). Repeatable
    #[arg(long, value_name = "GLOB")]
    pub redact_key: Vec<String>,

    /// Redact every match of PATTERN inside string values as `[REDACTED:LABEL]`.
    /// Repeatable
    #[arg(long, value_name = "LABEL=PATTERN")]
    pub redact_regex: Vec<String>,

    /// Arm only the rules given on the command line
    #[arg(long)]
    pub no_default_redactions: bool,
}

#[derive(Args, Debug)]
pub struct PlayArgs {
    /// Tape to play
    #[arg(value_name = "TAPE")]
    pub tape: PathBuf,

    /// Whether to reproduce the recorded gaps between messages
    #[arg(long, value_enum, default_value_t = PaceMode::Recorded)]
    pub pace: PaceMode,

    /// Multiplier on every recorded gap; 0.25 plays four times faster
    #[arg(long, default_value_t = 1.0, value_parser = positive_scale)]
    pub scale: f64,

    /// Upper bound on any single gap, in milliseconds; 0 means uncapped
    #[arg(long, default_value_t = 5000, value_name = "MS")]
    pub cap_ms: u64,

    /// Refuse (exit 1) when the client sends a method or prompt the tape does
    /// not hold, instead of playing the next recorded turn anyway
    #[arg(long)]
    pub strict: bool,

    /// Announce the recorded session id instead of minting a fresh one
    #[arg(long)]
    pub keep_session_id: bool,

    /// Answer a session's first prompt with the whole recorded session:
    /// later recorded prompts are replayed as `user_message_chunk` updates
    /// instead of waiting for the client to send them
    #[arg(long)]
    pub autoplay: bool,

    /// Refuse a tape whose fidelity block does not state this chunking
    #[arg(long, value_enum, value_name = "KIND")]
    pub require_chunking: Option<Chunking>,

    /// Refuse a tape whose fidelity block does not state this permissions value
    #[arg(long, value_enum, value_name = "KIND")]
    pub require_permissions: Option<Permissions>,
}

#[derive(Args, Debug)]
pub struct ServeArgs {
    /// Directories of `*.jsonl` tapes, each a group in the model picker
    #[arg(required = true, value_name = "DIR")]
    pub dirs: Vec<PathBuf>,

    /// Whether to reproduce the recorded gaps between messages
    #[arg(long, value_enum, default_value_t = PaceMode::Recorded)]
    pub pace: PaceMode,

    /// Multiplier on every recorded gap; 0.25 plays four times faster
    #[arg(long, default_value_t = 1.0, value_parser = positive_scale)]
    pub scale: f64,

    /// Upper bound on any single gap, in milliseconds; 0 means uncapped
    #[arg(long, default_value_t = 5000, value_name = "MS")]
    pub cap_ms: u64,
}

fn positive_scale(text: &str) -> Result<f64, String> {
    let scale: f64 = text.parse().map_err(|e| format!("{e}"))?;
    if scale > 0.0 && scale.is_finite() {
        Ok(scale)
    } else {
        Err("scale must be a positive number; use --pace none to drop pacing".into())
    }
}

#[derive(Args, Debug)]
pub struct ImportArgs {
    /// Claude Code session log (`~/.claude/projects/<project>/<session>.jsonl`)
    #[arg(value_name = "LOG")]
    pub source: PathBuf,

    /// Tape to write; defaults to `<session>.tape.jsonl` beside the log
    #[arg(short, long, value_name = "TAPE")]
    pub output: Option<PathBuf>,

    #[command(flatten)]
    pub redaction: RedactionArgs,
}
