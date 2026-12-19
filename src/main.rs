mod cli;

use acp_cassette::import;
use acp_cassette::play::{self, Pacer};
use acp_cassette::record;
use acp_cassette::redact::{Redactor, Rule};
use acp_cassette::serve;
use clap::Parser;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let cli = cli::Cli::parse();
    let code = match cli.command {
        cli::Command::Record(args) => {
            let redactor = redactor(&args.redaction)?;
            record::run(record::Options {
                output: args.output,
                agent: args.agent,
                redactor,
            })
            .await?
        }
        cli::Command::Play(args) => {
            play::run(play::Options {
                tape: args.tape,
                pacer: Pacer {
                    mode: args.pace,
                    scale: args.scale,
                    cap_ms: args.cap_ms,
                },
                strict: args.strict,
                keep_session_id: args.keep_session_id,
                autoplay: args.autoplay,
                require_chunking: args.require_chunking,
                require_permissions: args.require_permissions,
            })
            .await?
        }
        cli::Command::Serve(args) => {
            serve::run(serve::Options {
                dirs: args.dirs,
                pacer: Pacer {
                    mode: args.pace,
                    scale: args.scale,
                    cap_ms: args.cap_ms,
                },
            })
            .await?
        }
        cli::Command::Import(args) => {
            let redactor = redactor(&args.redaction)?;
            let output = args
                .output
                .unwrap_or_else(|| import::output_name_for(&args.source));
            let summary = import::run(import::Options {
                source: args.source,
                output,
                redactor,
            })?;
            eprintln!("{}", summary.line());
            0
        }
    };
    // why: the client-side stdin read parks a blocking thread that would keep
    // the process alive after the agent is gone; exiting takes it down.
    std::process::exit(code);
}

fn redactor(args: &cli::RedactionArgs) -> anyhow::Result<Redactor> {
    let mut redactor = if args.no_default_redactions {
        Redactor::none()
    } else {
        Redactor::defaults()
    };
    for glob in &args.redact_key {
        redactor = redactor.with_rule(Rule::key_glob(glob));
    }
    for spec in &args.redact_regex {
        let rule = Rule::parse_regex_spec(spec).map_err(anyhow::Error::msg)?;
        redactor = redactor.with_rule(rule);
    }
    Ok(redactor)
}
