//! `record`: a transparent stdio wrapper around a real ACP agent. Three pumps
//! run concurrently — client stdin to agent stdin, agent stdout to client
//! stdout, agent stderr through — and the two data pumps tee each line to the
//! recorder. Nothing is altered, reordered, or withheld on the wire.

mod recorder;

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use anyhow::Context;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::signal::unix::{SignalKind, signal};

pub use recorder::{Recorder, Summary};

use crate::redact::Redactor;
use crate::tape::Direction;

pub struct Options {
    pub output: PathBuf,
    pub agent: Vec<String>,
    pub redactor: Redactor,
}

type Shared = Arc<Mutex<Recorder>>;

/// Runs the wrapper to completion and returns the exit code to leave with:
/// the agent's own, or 130 on an interrupt.
pub async fn run(options: Options) -> anyhow::Result<i32> {
    let (program, args) = options
        .agent
        .split_first()
        .context("an agent command is required after `--`")?;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("cannot spawn agent {program:?}"))?;
    let agent_stdin = child.stdin.take().context("agent stdin")?;
    let agent_stdout = child.stdout.take().context("agent stdout")?;
    let agent_stderr = child.stderr.take().context("agent stderr")?;

    let recorder: Shared = Arc::new(Mutex::new(Recorder::new(
        options.output,
        options.agent.clone(),
        options.redactor,
    )));

    let to_agent = tokio::spawn(pump(
        tokio::io::stdin(),
        agent_stdin,
        Direction::ClientToAgent,
        Arc::clone(&recorder),
    ));
    let to_client = tokio::spawn(pump(
        agent_stdout,
        tokio::io::stdout(),
        Direction::AgentToClient,
        Arc::clone(&recorder),
    ));
    tokio::spawn(async move {
        let mut err = tokio::io::stderr();
        let _ = tokio::io::copy(&mut BufReader::new(agent_stderr), &mut err).await;
    });

    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;

    // why: the client-side stdin read is a blocking thread that cannot be
    // cancelled, so once the agent closes stdout the wrapper does not wait for
    // the client to release stdin — it finalizes and lets the process exit
    // take the thread down. `to_agent` finishing first (client EOF) is the
    // normal shutdown: the agent sees EOF on its stdin and exits, which then
    // closes its stdout.
    let code = tokio::select! {
        _ = to_client => child.wait().await.map_or(1, exit_code),
        _ = term.recv() => interrupt(&mut child).await,
        _ = int.recv() => interrupt(&mut child).await,
    };
    to_agent.abort();
    finalize(&recorder);
    Ok(code)
}

async fn interrupt(child: &mut tokio::process::Child) -> i32 {
    let _ = child.kill().await;
    130
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .or_else(|| status.signal().map(|s| 128 + s))
        .unwrap_or(1)
}

fn finalize(recorder: &Shared) {
    let mut guard = match recorder.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    match guard.finalize() {
        Ok(summary) if !summary.written => eprintln!(
            "acp-cassette record: captured no ACP handshake, so no tape was written to {}. \
             Nothing drove the wrapper: its stdin is the client's, so point the client at \
             this command.",
            guard.output().display()
        ),
        Ok(summary) => {
            if summary.not_jsonrpc > 0 {
                eprintln!(
                    "acp-cassette record: {} wire line(s) were not JSON-RPC and are kept as raw",
                    summary.not_jsonrpc
                );
            }
        }
        Err(err) => eprintln!("acp-cassette record: {err}"),
    }
}

/// Forward newline-delimited lines from `reader` to `writer`, teeing each to
/// the recorder before it is forwarded. A final unterminated fragment at EOF
/// is forwarded too. Returns when the source closes or the sink breaks.
async fn pump<R, W>(reader: R, mut writer: W, direction: Direction, recorder: Shared)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::with_capacity(8192);
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        {
            let line = String::from_utf8_lossy(&buf);
            let mut guard = match recorder.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Err(err) = guard.on_line(direction, &line) {
                eprintln!("acp-cassette record: {err}");
            }
        }
        if writer.write_all(&buf).await.is_err() || writer.flush().await.is_err() {
            break;
        }
    }
    let _ = writer.shutdown().await;
}
