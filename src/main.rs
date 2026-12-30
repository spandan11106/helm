mod config;
mod handoff;
mod opencode;
mod run;
mod stats;
mod workspace;

use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "helm", version, about = "Controlled multi-model coding loops")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Implement a coding task in a fresh worktree under ~/.helm/runs
    Implement {
        /// Task to give to the main agent
        task: String,
        /// Optional plan document; the main agent splits it into sub-teams
        #[arg(long, value_name = "FILE")]
        plan: Option<PathBuf>,
    },
    /// Show cost and token usage broken down by role and team
    Stats {
        /// Run id under ~/.helm/runs, or a path to run.json
        run_ref: String,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Implement { task, plan } => {
            let cwd = match std::env::current_dir() {
                Ok(path) => path,
                Err(err) => {
                    eprintln!("helm: failed to determine current directory: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let plan_doc = match plan {
                Some(path) => match std::fs::read_to_string(&path) {
                    Ok(text) => Some(text),
                    Err(err) => {
                        eprintln!("helm: failed to read plan {}: {err}", path.display());
                        return ExitCode::FAILURE;
                    }
                },
                None => None,
            };
            match run::execute(&cwd, &task, plan_doc.as_deref()).await {
                Ok(record) => {
                    let outcome = record
                        .outcome
                        .as_ref()
                        .expect("run::execute always records an outcome");
                    println!("{}", outcome.describe());
                    println!("run: {}", record.run_dir.display());
                    if outcome.is_approved() {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::from(1)
                    }
                }
                Err(err) => {
                    eprintln!("helm: {err:#}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::Stats { run_ref } => match stats::print_stats(&run_ref) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("helm: {err:#}");
                ExitCode::FAILURE
            }
        },
    }
}
