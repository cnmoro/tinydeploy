mod adaptive;
mod agent;
mod cli;
mod client;
mod config;
mod cron;
mod exec;
mod git;
mod http;
mod jenkins;
mod junit;
mod model;
mod server;
mod store;
mod sys;
mod util;
mod vault;

use std::process::ExitCode;
use util::{Context, Result};

const MANUAL: &str = include_str!("../MANUAL.md");

const HELP: &str = "tinydeploy — small CI/CD server and agent in one binary

Set up
  init [DIR]                    write a starter configuration
  validate                      check the configuration and job files
  user add|passwd|rm NAME       web accounts (--role admin|operator|viewer)
  user list
  secret set|rm NAME            encrypted values (read from stdin)
  secret list
  token create|rm NAME          API tokens (--role ...)
  token list
  hooks sync [--dry-run]        create or update GitLab/GitHub webhooks
  notify-test NAME              send a test notification
  import-jenkins HOME           convert Jenkins jobs (-o DIR, --agent NAME, --enable)
  backup FILE.tar.gz            archive configuration and state
  systemd server|agent          print a service unit

Run
  server                        controller, web interface and local agent
  agent --server URL            remote agent (--token-file F, --data DIR)

Remote control (TINYDEPLOY_URL and TINYDEPLOY_TOKEN)
  jobs [--json]                 list jobs
  run JOB [--sha SHA] [-f]      queue a run; -f follows the log
  runs JOB [--json]             run history
  logs JOB [N] [-f]             show a log
  cancel JOB N                  cancel a run

  manual                        full reference, written for people and AI agents
  version

Commands that read files accept -c FILE (default: $TINYDEPLOY_CONFIG or ./tinydeploy.yml).
";

fn run_agent(args: &cli::Args) -> Result<()> {
    let server = args
        .option("server")
        .map(str::to_string)
        .or_else(|| std::env::var("TINYDEPLOY_URL").ok())
        .ok_or("pass --server URL")?;
    let token = match args.option("token-file") {
        Some(f) => std::fs::read_to_string(f).context(f)?.trim().to_string(),
        None => std::env::var("TINYDEPLOY_TOKEN")
            .map_err(|_| "pass --token-file or set TINYDEPLOY_TOKEN")?,
    };
    if server.starts_with("http://") {
        eprintln!(
            "note: secrets travel unencrypted over http://; use it only on a private, trusted network"
        );
    }
    let data = args.option("data").unwrap_or("agent-data");
    std::fs::create_dir_all(data).context(data)?;
    let data = sys::canonicalize(data.as_ref()).context(data)?;
    println!(
        "tinydeploy agent {} connecting to {server}",
        env!("CARGO_PKG_VERSION")
    );
    agent::Agent {
        server,
        token,
        data,
    }
    .run()
}

fn dispatch() -> Result<()> {
    let args = cli::Args::parse(std::env::args().skip(1))?;
    let command = args.word(0).unwrap_or(if args.flag("version") {
        "version"
    } else {
        "help"
    });
    match command {
        "server" => server::run(args.config_path()),
        "agent" => run_agent(&args),
        "init" => cli::init(&args),
        "validate" => cli::validate(&args),
        "secret" => cli::secret(&args),
        "user" => cli::user(&args),
        "token" => cli::token(&args),
        "hooks" => cli::hooks(&args),
        "notify-test" => cli::notify_test(&args),
        "import-jenkins" => cli::import_jenkins(&args),
        "backup" => cli::backup(&args),
        "systemd" => cli::systemd(&args),
        "jobs" | "run" | "runs" | "logs" | "cancel" => cli::remote(command, &args),
        "manual" => {
            // Ignore a closed pipe, as in `tinydeploy manual | head`.
            use std::io::Write;
            let _ = std::io::stdout().write_all(MANUAL.as_bytes());
            Ok(())
        }
        "version" => {
            println!("tinydeploy {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "help" => {
            print!("{HELP}");
            Ok(())
        }
        other => Err(format!("unknown command '{other}' (see: tinydeploy help)")),
    }
}

fn main() -> ExitCode {
    match dispatch() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("tinydeploy: {e}");
            ExitCode::FAILURE
        }
    }
}
