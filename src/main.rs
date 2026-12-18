//! nucleoctl: run Núcleo at home.
//!
//! Every command that changes anything prints its plan and changes nothing unless it is given `--apply`.
//!
//! Exit codes: 0 success, 1 an error, 2 a usage error, 3 the gateway was found but is not running and healthy.

mod docker;
mod install;
mod release;
mod runtime;
mod self_update;
mod status;
mod update;

use std::ffi::OsStr;
use std::path::Path;
use std::process::ExitCode;

use anyhow::Context;
use clap::{Parser, Subcommand};

/// The name kubectl looks for on PATH to run `kubectl nucleo <command>`.
const KUBECTL_PLUGIN_NAME: &str = "kubectl-nucleo";

#[derive(Parser)]
#[command(
    name = "nucleoctl",
    version = self_update::VERSION,
    about = "Run Núcleo at home: install and status, and soon update, rollback and backup"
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
    /// Set up a gateway on this machine's Docker. Prints the plan; changes nothing without --apply.
    Install {
        /// The Núcleo release to install, such as 0.0.1-dev.137. The newest release when omitted.
        #[arg(long, conflicts_with = "image")]
        version: Option<String>,
        /// A full image reference to install instead of a Núcleo release.
        #[arg(long)]
        image: Option<String>,
        /// The host address the Control UI is published on. 0.0.0.0 opens it to the network.
        #[arg(long, default_value = install::DEFAULT_LISTEN)]
        listen: String,
        /// The host port the Control UI is published on.
        #[arg(long, default_value_t = install::DEFAULT_PORT)]
        port: u16,
        /// The gateway container's name.
        #[arg(long, default_value = install::DEFAULT_NAME)]
        name: String,
        /// The named volume that keeps the gateway's state.
        #[arg(long, default_value = install::DEFAULT_VOLUME)]
        volume: String,
        /// Make the install, rather than only printing the plan.
        #[arg(long)]
        apply: bool,
    },
    /// Move the install to another release, keeping the old one for rollback. Prints the plan; changes nothing
    /// without --apply.
    Update {
        /// The Núcleo release to move to, such as 0.0.1-dev.138. The newest release when omitted.
        #[arg(long, conflicts_with = "image")]
        version: Option<String>,
        /// A full image reference to move to instead of a Núcleo release.
        #[arg(long)]
        image: Option<String>,
        /// The gateway container's name. Found by its image when there is only one.
        #[arg(long)]
        container: Option<String>,
        /// How long the new version has to become healthy, in seconds.
        #[arg(long, default_value_t = update::DEFAULT_HEALTH_DEADLINE_SECS)]
        health_deadline: u64,
        /// Leave a failed update in place for inspection instead of rolling back by itself.
        #[arg(long)]
        no_rollback: bool,
        /// Allow moving to an older release than the one running.
        #[arg(long)]
        allow_downgrade: bool,
        /// Take over a gateway nucleoctl did not make, such as one Docker Compose runs. The new container keeps
        /// every setting of the old one and is nucleoctl's from then on.
        #[arg(long)]
        adopt: bool,
        /// Take no copy of the state before the update, because something else backs it up (needed when the state
        /// is a folder on the host rather than a Docker volume).
        #[arg(long)]
        no_state_backup: bool,
        /// Set environment variables in the new container from a file of NAME=value lines, or from standard input
        /// with `-`. The plan names the variables and never shows a value. With the running image, this recreates
        /// the gateway with a new environment, such as a rotated key, and rollback returns to the old one.
        #[arg(long, value_name = "FILE")]
        env_file: Option<std::path::PathBuf>,
        /// Make the update, rather than only printing the plan.
        #[arg(long)]
        apply: bool,
    },
    /// Return to the release and state from before the last update. Prints the plan; changes nothing without --apply.
    Rollback {
        /// The gateway container's name. Found by its image when there is only one.
        #[arg(long)]
        container: Option<String>,
        /// How long the old version has to become healthy, in seconds.
        #[arg(long, default_value_t = update::DEFAULT_HEALTH_DEADLINE_SECS)]
        health_deadline: u64,
        /// Make the rollback, rather than only printing the plan.
        #[arg(long)]
        apply: bool,
    },
    /// Move nucleoctl itself to the newest release, or the one --version names, checked against the release's
    /// SHA256SUMS. Prints the plan; changes nothing without --apply.
    SelfUpdate {
        /// The nucleoctl release to move to, such as 0.1.0-dev.18. The newest release when omitted.
        #[arg(long)]
        version: Option<String>,
        /// Replace this binary, rather than only printing the plan.
        #[arg(long)]
        apply: bool,
    },
    /// Print the gateway's sign-in token.
    Token {
        /// The gateway container's name. Found by its image when there is only one.
        #[arg(long)]
        container: Option<String>,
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
        Command::Install { version, image, listen, port, name, volume, apply } => {
            let image = match (image, version) {
                (Some(image), _) => image,
                (None, Some(version)) => release::image_for_version(release::DEFAULT_IMAGE_REPO, &version),
                (None, None) => release::newest_image(release::DEFAULT_RELEASES_REPO)?,
            };
            let options = install::Options { image, name, volume, listen, port };
            let docker = docker::DockerRuntime::connect().await?;
            install::check(&docker, &options).await?;
            if !apply {
                print_plan("install", "install", &install::plan(&options));
                return Ok(ExitCode::SUCCESS);
            }
            let installed = install::apply(&docker, &options, &mut |line| println!("{line}")).await?;
            println!();
            println!("Núcleo is running. Open the Control UI at {}", installed.url);
            println!("Sign in with the gateway's token, which nucleoctl token prints.");
            Ok(ExitCode::SUCCESS)
        }
        Command::Update {
            version,
            image,
            container,
            health_deadline,
            no_rollback,
            allow_downgrade,
            adopt,
            no_state_backup,
            env_file,
            apply,
        } => {
            let env = match env_file {
                None => Default::default(),
                Some(path) => {
                    let text = if path.as_os_str() == "-" {
                        std::io::read_to_string(std::io::stdin())
                            .context("reading the environment from standard input")?
                    } else {
                        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?
                    };
                    update::parse_env(&text)?
                }
            };
            let image = match (image, version) {
                (Some(image), _) => image,
                (None, Some(version)) => release::image_for_version(release::DEFAULT_IMAGE_REPO, &version),
                (None, None) => release::newest_image(release::DEFAULT_RELEASES_REPO)?,
            };
            let options = update::UpdateOptions {
                container,
                image,
                health_deadline: std::time::Duration::from_secs(health_deadline),
                auto_rollback: !no_rollback,
                allow_downgrade,
                adopt,
                state_backup: !no_state_backup,
                env,
            };
            let docker = docker::DockerRuntime::connect().await?;
            if !apply {
                let prepared = update::prepare(&docker, &options).await?;
                print_plan("update", "update", &update::plan_update(&prepared, &options));
                return Ok(ExitCode::SUCCESS);
            }
            let updated = update::apply_update(&docker, &options, &mut |line| println!("{line}")).await?;
            println!();
            if updated.from.is_some() && updated.from == updated.to {
                println!(
                    "Recreated with the new environment, still at {}. nucleoctl rollback returns to the old container.",
                    updated.to.as_deref().unwrap_or_default()
                );
            } else {
                println!(
                    "Updated from {} to {}. nucleoctl rollback returns to the old version and state.",
                    updated.from.as_deref().unwrap_or("an unknown version"),
                    updated.to.as_deref().unwrap_or("an unknown version")
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Rollback { container, health_deadline, apply } => {
            let docker = docker::DockerRuntime::connect().await?;
            let plan = update::prepare_rollback(&docker, container.as_deref()).await?;
            if !apply {
                print_plan("rollback", "roll back", &update::plan_rollback(&plan));
                return Ok(ExitCode::SUCCESS);
            }
            let deadline = std::time::Duration::from_secs(health_deadline);
            update::apply_rollback(&docker, &plan, deadline, &mut |line| println!("{line}")).await?;
            println!();
            println!("Rolled back.");
            Ok(ExitCode::SUCCESS)
        }
        Command::SelfUpdate { version, apply } => {
            let plan = self_update::plan(version.as_deref())?;
            if plan.to == plan.from {
                println!("nucleoctl {} is already the release asked for.", plan.from);
                return Ok(ExitCode::SUCCESS);
            }
            if !apply {
                print_plan("self-update", "update nucleoctl", &self_update::render(&plan));
                return Ok(ExitCode::SUCCESS);
            }
            self_update::apply(&plan, &mut |line| println!("{line}"))?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Token { container } => {
            let docker = docker::DockerRuntime::connect().await?;
            println!("{}", install::token(&docker, container.as_deref()).await?);
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn print_plan(command: &str, verb: &str, steps: &[String]) {
    println!("nucleoctl {command} will:");
    for (i, step) in steps.iter().enumerate() {
        println!("  {}. {step}", i + 1);
    }
    println!("Nothing has changed. Run it again with --apply to {verb}.");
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
