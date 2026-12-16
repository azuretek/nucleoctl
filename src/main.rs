//! nucleoctl: run Núcleo at home.
//!
//! Every command that changes anything prints its plan and changes nothing unless it is given `--apply`.
//!
//! Exit codes: 0 success, 1 an error, 2 a usage error, 3 the gateway was found but is not running and healthy.

mod docker;
mod runtime;
mod status;

use std::ffi::OsStr;
use std::path::Path;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

/// The name kubectl looks for on PATH to run `kubectl nucleo <command>`.
const KUBECTL_PLUGIN_NAME: &str = "kubectl-nucleo";

#[derive(Parser)]
#[command(
    name = "nucleoctl",
    version,
    about = "Run Núcleo at home: status, and soon install, update, rollback and backup"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show the gateway: state, health, release, image digest and state volumes.
    Status {
        /// The gateway container's name. Found by its image when there is only one.
        #[arg(long)]
        container: Option<String>,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
}

fn invoked_as_kubectl_plugin(argv0: Option<&OsStr>) -> bool {
    argv0.and_then(|a| Path::new(a).file_stem()).is_some_and(|stem| stem == KUBECTL_PLUGIN_NAME)
}

fn main() -> ExitCode {
    if invoked_as_kubectl_plugin(std::env::args_os().next().as_deref()) {
        eprintln!(
            "{KUBECTL_PLUGIN_NAME}: the Kubernetes backend is not available yet; run nucleoctl against Docker for now"
        );
        return ExitCode::from(1);
    }
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("nucleoctl: cannot start: {err}");
            return ExitCode::from(1);
        }
    };
    match runtime.block_on(run(cli)) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("nucleoctl: {err:#}");
            ExitCode::from(1)
        }
    }
}

async fn run(cli: Cli) -> anyhow::Result<ExitCode> {
    match cli.command {
        Command::Status { container, json } => {
            let docker = docker::DockerRuntime::connect().await?;
            let status = status::status(&docker, container.as_deref()).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                print!("{}", status::render(&status));
            }
            Ok(if status.is_healthy() { ExitCode::SUCCESS } else { ExitCode::from(3) })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kubectl_plugin_name_is_recognised_with_or_without_a_path_or_extension() {
        for argv0 in ["kubectl-nucleo", "/usr/local/bin/kubectl-nucleo", "kubectl-nucleo.exe"] {
            assert!(invoked_as_kubectl_plugin(Some(OsStr::new(argv0))), "{argv0}");
        }
        // A backslash separates path components only on Windows.
        #[cfg(windows)]
        assert!(invoked_as_kubectl_plugin(Some(OsStr::new(r"C:\tools\kubectl-nucleo.exe"))));
        for argv0 in ["nucleoctl", "/usr/bin/nucleoctl", "nucleoctl.exe", "kubectl"] {
            assert!(!invoked_as_kubectl_plugin(Some(OsStr::new(argv0))), "{argv0}");
        }
        assert!(!invoked_as_kubectl_plugin(None));
    }

    #[test]
    fn the_cli_definition_is_consistent() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
