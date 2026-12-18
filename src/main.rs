//! nucleoctl: run Núcleo at home.
//!
//! Every command that changes anything prints its plan and changes nothing unless it is given `--apply`.
//!
//! Exit codes: 0 success, 1 an error, 2 a usage error, 3 the gateway was found but is not running and healthy, 4 a
//! detached run is still going.

mod build;
mod docker;
mod install;
mod release;
mod runs;
mod runtime;
mod self_update;
mod status;
mod update;

use std::ffi::{OsStr, OsString};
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
        /// Show one detached run instead of the gateway: its state and where its log is. Exits 0 when it is done, 1
        /// when it failed and 4 while it is still going.
        #[arg(long, value_name = "ID", conflicts_with = "container")]
        run: Option<String>,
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
        /// Build the Dockerfile in this folder, whose FROM names a Núcleo release, tag the image
        /// nucleo-gateway:<release>-local from the release it is built on, and move to it. The build happens even
        /// when only printing the plan; it changes no container.
        #[arg(long, value_name = "DIR", conflicts_with_all = ["image", "version"])]
        build: Option<std::path::PathBuf>,
        /// A build argument for --build, as NAME=value. Repeat it for more.
        #[arg(long = "build-arg", value_name = "NAME=value", requires = "build")]
        build_args: Vec<String>,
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
        /// Do the work in a process of its own that outlives this one, such as an assistant in the gateway being
        /// restarted, and return once it is running. Its log and state are kept under nucleoctl's state folder
        /// (NUCLEOCTL_STATE_DIR to choose it), and nucleoctl status shows them.
        #[arg(long, requires = "apply")]
        detach: bool,
        /// The detached run this process is; set by --detach.
        #[arg(long = "run-id", hide = true)]
        run_id: Option<String>,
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
        /// Do the work in a process of its own that outlives this one, such as an assistant in the gateway being
        /// restarted, and return once it is running. Its log and state are kept under nucleoctl's state folder
        /// (NUCLEOCTL_STATE_DIR to choose it), and nucleoctl status shows them.
        #[arg(long, requires = "apply")]
        detach: bool,
        /// The detached run this process is; set by --detach.
        #[arg(long = "run-id", hide = true)]
        run_id: Option<String>,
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
    if let Some(reads_stdin) = cli.command.detach() {
        return report(start_detached(reads_stdin));
    }
    // A detached run holds the run lock while it works and records how it ended.
    let running = match cli.command.run_id() {
        None => None,
        Some(id) => match runs::state_root().and_then(|root| runs::begin(&root, id)) {
            Ok(running) => {
                println!("Detached run {id}");
                Some(running)
            }
            Err(err) => return report(Err(err)),
        },
    };
    let outcome = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime.block_on(run(cli)),
        Err(err) => Err(anyhow::anyhow!("cannot start: {err}")),
    };
    if let Some(running) = running {
        running.finish(&match &outcome {
            Ok(_) => Ok(()),
            Err(err) => Err(anyhow::anyhow!("{err:#}")),
        });
    }
    report(outcome)
}

fn report(outcome: anyhow::Result<ExitCode>) -> ExitCode {
    match outcome {
        Ok(code) => code,
        Err(err) => {
            eprintln!("nucleoctl: {err:#}");
            ExitCode::from(1)
        }
    }
}

impl Command {
    /// For --detach, whether the work reads standard input, which the detached run is then given.
    fn detach(&self) -> Option<bool> {
        match self {
            Command::Update { detach: true, env_file, .. } => Some(env_file.as_deref() == Some(Path::new("-"))),
            Command::Rollback { detach: true, .. } => Some(false),
            _ => None,
        }
    }

    fn run_id(&self) -> Option<&str> {
        match self {
            Command::Update { run_id, .. } | Command::Rollback { run_id, .. } => run_id.as_deref(),
            _ => None,
        }
    }
}

/// Starts this command again as a detached run and says where to follow it.
fn start_detached(reads_stdin: bool) -> anyhow::Result<ExitCode> {
    let input = if reads_stdin {
        Some(std::io::read_to_string(std::io::stdin()).context("reading standard input")?)
    } else {
        None
    };
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let run = runs::detach(&runs::state_root()?, &args, input.as_deref())?;
    println!("Started detached run {}.", run.id);
    println!("Log:   {}", run.log.display());
    println!("State: {}", run.log.with_file_name("state").display());
    println!("nucleoctl status --run {} shows how it is going.", run.id);
    Ok(ExitCode::SUCCESS)
}

async fn run(cli: Cli) -> anyhow::Result<ExitCode> {
    match cli.command {
        Command::Status { container, json, run } => {
            if let Some(id) = run {
                let run = runs::read(&runs::state_root()?, &id)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&run)?);
                } else {
                    print!("{}", runs::render(&run));
                }
                return Ok(if run.done() {
                    ExitCode::SUCCESS
                } else if run.failed() {
                    ExitCode::from(1)
                } else {
                    ExitCode::from(4)
                });
            }
            // The last detached run is shown when there is one; a state folder that cannot be found hides nothing else.
            let last_run = runs::state_root().ok().and_then(|root| runs::latest(&root).ok().flatten());
            let docker = docker::DockerRuntime::connect().await?;
            let status = status::status(&docker, container.as_deref()).await?;
            if json {
                let mut value = serde_json::to_value(&status)?;
                if let Some(run) = &last_run {
                    value["last_run"] = serde_json::to_value(run)?;
                }
                println!("{}", serde_json::to_string_pretty(&value)?);
            } else {
                print!("{}", status::render(&status));
                if let Some(run) = &last_run {
                    print!("{}", runs::render_last(run));
                }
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
            build,
            build_args,
            container,
            health_deadline,
            no_rollback,
            allow_downgrade,
            adopt,
            no_state_backup,
            env_file,
            apply,
            ..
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
            let docker = docker::DockerRuntime::connect().await?;
            let image = match (build, image, version) {
                (Some(dir), _, _) => {
                    let args = build::parse_args(&build_args)?;
                    println!("Building {}", dir.display());
                    let tag = build::build(&docker, &dir, &args, &mut |line| println!("  {line}")).await?;
                    println!("Built {tag}");
                    println!();
                    tag
                }
                (None, Some(image), _) => image,
                (None, None, Some(version)) => release::image_for_version(release::DEFAULT_IMAGE_REPO, &version),
                (None, None, None) => release::newest_image(release::DEFAULT_RELEASES_REPO)?,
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
        Command::Rollback { container, health_deadline, apply, .. } => {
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
