//! nucleoctl: run Núcleo at home.
//!
//! Every command that changes anything prints its plan and changes nothing unless it is given `--apply`.
//!
//! Exit codes: 0 success, 1 an error, 2 a usage error, 3 the gateway was found but is not running and healthy, 4 a
//! detached run is still going.

mod build;
mod connect;
mod cuate;
mod docker;
mod install;
mod ready;
mod release;
mod runs;
mod runtime;
mod secrets;
mod self_update;
mod spec;
mod ssh;
mod status;
mod update;

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::ExitCode;

use anyhow::Context;
use clap::{Args, Parser, Subcommand};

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
        /// The Núcleo release to install, such as 0.0.1-dev.137. The newest release on the channel when omitted.
        #[arg(long, conflicts_with = "image")]
        version: Option<String>,
        /// The release channel: stable takes the newest full release, dev the newest build, pre-releases included.
        /// Stable when omitted. The gateway is labelled with it, and later updates follow it.
        #[arg(long, value_enum)]
        channel: Option<release::Channel>,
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
        /// Seconds the runtime waits after SIGTERM before it kills the gateway. The gateway is told the same deadline
        /// and sizes its shutdown to fit; 30 seconds lets it run where an instance is reclaimed at short notice.
        #[arg(long, value_name = "SECONDS", default_value_t = install::DEFAULT_STOP_TIMEOUT_S, value_parser = clap::value_parser!(i64).range(1..=3600))]
        stop_timeout: i64,
        /// Make the install, rather than only printing the plan.
        #[arg(long)]
        apply: bool,
    },
    /// Move the install to another release, keeping the old one for rollback. Prints the plan; changes nothing
    /// without --apply.
    Update {
        /// The Núcleo release to move to, such as 0.0.1-dev.138. The newest release on the channel when omitted.
        #[arg(long, conflicts_with = "image")]
        version: Option<String>,
        /// The release channel: stable takes the newest full release, dev the newest build, pre-releases included.
        /// The gateway's own channel when omitted, from its label, or stable. Naming one switches the gateway to it.
        #[arg(long, value_enum)]
        channel: Option<release::Channel>,
        /// A full image reference to move to instead of a Núcleo release.
        #[arg(long)]
        image: Option<String>,
        /// Build the Dockerfile in this folder, whose FROM names a Núcleo release, tag the image
        /// nucleo-gateway:<release>-local from the release it is built on, and move to it. A Dockerfile that declares
        /// ARG NUCLEO_IMAGE is given the channel's newest release image, or --version's, as that argument. The build
        /// happens even when only printing the plan; it changes no container.
        #[arg(long, value_name = "DIR", conflicts_with = "image")]
        build: Option<std::path::PathBuf>,
        /// A build argument for --build, as NAME=value. Repeat it for more.
        #[arg(long = "build-arg", value_name = "NAME=value", requires = "build")]
        build_args: Vec<String>,
        /// The gateway container's name. Found by its image when there is only one.
        #[arg(long)]
        container: Option<String>,
        /// How long the new version has to report ready on /readyz, in seconds.
        #[arg(long, default_value_t = update::DEFAULT_HEALTH_DEADLINE_SECS)]
        health_deadline: u64,
        /// How long the new version must stay ready after it first is, in seconds, before the update succeeds; 0
        /// skips it. Falling out of ready during it rolls back as a missed deadline does.
        #[arg(long, value_name = "SECONDS", default_value_t = ready::DEFAULT_SOAK_SECS)]
        soak: u64,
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
        /// Apply a Docker Compose file in the format nucleoctl spec writes: the gateway section's settings go onto
        /// the new gateway, and each sidecar it lists is created, recreated or kept in the gateway's network. The
        /// file's image is used unless --image, --build, --version or --channel names one. Values written as
        /// ${NAME} keep the running container's, or take --env-file's.
        #[arg(long, value_name = "FILE")]
        spec: Option<std::path::PathBuf>,
        /// Seconds the runtime waits after SIGTERM before it kills the new gateway; the old container's when omitted.
        /// The gateway is told the same deadline as OPENCLAW_STOP_TIMEOUT_MS.
        #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(i64).range(1..=3600))]
        stop_timeout: Option<i64>,
        /// Make the update, rather than only printing the plan.
        #[arg(long)]
        apply: bool,
        /// Do the work in a process of its own that outlives this one, such as an assistant in the gateway being
        /// restarted, and return once it is running. Its log and state are kept under nucleoctl's state folder
        /// (NUCLEOCTL_STATE_DIR to choose it), and nucleoctl status shows them.
        #[arg(long, requires = "apply")]
        detach: bool,
        /// After it succeeds, ask the gateway for one model answer, from MODEL (provider/model) or the default
        /// model, and report how it went. A failed probe is a warning: the command still succeeds.
        #[arg(long, value_name = "MODEL", num_args = 0..=1, default_missing_value = "")]
        probe_model: Option<String>,
        /// The detached run this process is; set by --detach.
        #[arg(long = "run-id", hide = true)]
        run_id: Option<String>,
    },
    /// Return to the release and state from before the last update. Prints the plan; changes nothing without --apply.
    Rollback {
        /// The gateway container's name. Found by its image when there is only one.
        #[arg(long)]
        container: Option<String>,
        /// How long the old version has to report ready on /readyz, in seconds.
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
        /// After it succeeds, ask the gateway for one model answer, from MODEL (provider/model) or the default
        /// model, and report how it went. A failed probe is a warning: the command still succeeds.
        #[arg(long, value_name = "MODEL", num_args = 0..=1, default_missing_value = "")]
        probe_model: Option<String>,
        /// The detached run this process is; set by --detach.
        #[arg(long = "run-id", hide = true)]
        run_id: Option<String>,
    },
    /// Move nucleoctl itself to the newest release, or the one --version names, checked against the release's
    /// SHA256SUMS. Prints the plan; changes nothing without --apply.
    SelfUpdate {
        /// The nucleoctl release to move to, such as 0.1.0-dev.18. The newest release on the channel when omitted.
        #[arg(long)]
        version: Option<String>,
        /// The release channel: stable takes the newest full release, dev the newest build, pre-releases included.
        /// The channel last used when omitted, or stable. Naming one switches to it.
        #[arg(long, value_enum)]
        channel: Option<release::Channel>,
        /// Replace this binary, rather than only printing the plan.
        #[arg(long)]
        apply: bool,
    },
    /// The gateway's environment variables: name them, or set or unset them by recreating the gateway on its own
    /// image, with rollback.
    Env {
        #[command(subcommand)]
        action: EnvAction,
    },
    /// The gateway's own secret store, which needs no restart: name, set, import or remove entries. Values are read
    /// from standard input or a file and never printed.
    Secret {
        #[command(subcommand)]
        action: SecretAction,
    },
    /// Print the gateway and the containers in its network as a Docker Compose file, or as Kubernetes manifests.
    /// Reads only. No environment value is printed: each variable is named, to be supplied as ${NAME} or from a
    /// Secret.
    Spec {
        /// The gateway container's name. Found by its image when there is only one.
        #[arg(long)]
        container: Option<String>,
        /// compose for a Docker Compose file, kubernetes for manifests to apply with kubectl.
        #[arg(long, value_enum, default_value_t)]
        format: spec::Format,
    },
    /// Cuate's server on a Mac as the gateway's iMessage transport: install a new one or adopt the one that runs,
    /// connect the gateway to it, check it, and disconnect. Every change is one of Cuate's own commands over ssh.
    Cuate {
        #[command(subcommand)]
        action: CuateAction,
    },
    /// Print a QR code the Núcleo app scans to pair with the gateway: its address and a code that pairs one device,
    /// once, and expires within minutes. It never holds the gateway's token.
    Connect {
        /// The gateway container's name. Found by its image when there is only one.
        #[arg(long)]
        container: Option<String>,
        /// The address the phone reaches the gateway at, such as https://gateway.example.ts.net. The gateway's own
        /// published address when omitted.
        #[arg(long)]
        url: Option<String>,
    },
    /// Print the gateway's sign-in token.
    Token {
        /// The gateway container's name. Found by its image when there is only one.
        #[arg(long)]
        container: Option<String>,
    },
}

#[derive(Args)]
struct Roll {
    /// The gateway container's name. Found by its image when there is only one.
    #[arg(long)]
    container: Option<String>,
    /// How long the recreated gateway has to report ready on /readyz, in seconds.
    #[arg(long, default_value_t = update::DEFAULT_HEALTH_DEADLINE_SECS)]
    health_deadline: u64,
    /// How long the recreated gateway must stay ready, as update --soak does.
    #[arg(long, value_name = "SECONDS", default_value_t = ready::DEFAULT_SOAK_SECS)]
    soak: u64,
    /// Leave a failed change in place for inspection instead of rolling back by itself.
    #[arg(long)]
    no_rollback: bool,
    /// Take over a gateway nucleoctl did not make, as update --adopt does.
    #[arg(long)]
    adopt: bool,
    /// Take no copy of the state first, as update --no-state-backup does.
    #[arg(long)]
    no_state_backup: bool,
    /// Make the change, rather than only printing the plan.
    #[arg(long)]
    apply: bool,
    /// Do the work in a process of its own that outlives this one, as update --detach does.
    #[arg(long, requires = "apply")]
    detach: bool,
    /// The detached run this process is; set by --detach.
    #[arg(long = "run-id", hide = true)]
    run_id: Option<String>,
}

#[derive(Subcommand)]
enum EnvAction {
    /// Name the gateway's environment variables, never showing a value.
    List {
        /// The gateway container's name. Found by its image when there is only one.
        #[arg(long)]
        container: Option<String>,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Set environment variables by recreating the gateway on its own image, rolling back if it does not come back
    /// healthy. Prints the plan; changes nothing without --apply.
    Set {
        /// The variable to set. Its value is read from standard input with --apply, so it never appears in a
        /// command line.
        #[arg(required_unless_present = "from", conflicts_with = "from")]
        name: Option<String>,
        /// Set every NAME=value line in this file, or in standard input with -.
        #[arg(long, value_name = "FILE")]
        from: Option<std::path::PathBuf>,
        #[command(flatten)]
        roll: Roll,
    },
    /// Remove environment variables the gateway's container sets, by recreating it on its own image. Prints the
    /// plan; changes nothing without --apply.
    Unset {
        #[arg(required = true)]
        names: Vec<String>,
        #[command(flatten)]
        roll: Roll,
    },
}

#[derive(Subcommand)]
enum CuateAction {
    /// Set up a new Cuate server on a Mac with Cuate's own commands: a checkout if there is none, init, doctor (and
    /// stop if it fails), service install, then service status. Refuses when a Cuate server already runs there; adopt
    /// that one instead. Prints the plan; changes nothing without --apply.
    Install {
        /// The Mac, as ssh reaches it: user@host or a Host from the ssh config.
        #[arg(long)]
        host: String,
        /// Run the server from a verified release under an install root, updated automatically, rather than from
        /// the checkout.
        #[arg(long)]
        release: bool,
        /// The Cuate release to install, such as 0.4.2-dev.7; implies --release.
        #[arg(long, value_name = "V")]
        version: Option<String>,
        /// The server's data folder on the Mac; Cuate's default when omitted.
        #[arg(long, value_name = "DIR")]
        data: Option<String>,
        /// The install root for --release; Cuate's default when omitted.
        #[arg(long, value_name = "ROOT")]
        install_root: Option<String>,
        /// The Cuate checkout on the Mac, cloned there when it is missing.
        #[arg(long, value_name = "DIR", default_value = cuate::DEFAULT_CHECKOUT)]
        checkout: String,
        /// Publish the server on the Mac's tailnet name with tailscale serve, so the gateway can reach it.
        #[arg(long)]
        tailscale: bool,
        /// Install it, rather than only printing the plan.
        #[arg(long)]
        apply: bool,
    },
    /// Connect the gateway to the Cuate server that runs on the Mac, adopting it as it is: its version, data folder,
    /// sending switch, update settings, tokens and other hooks are read and never changed. Creates a token with the
    /// agent scope for the allowlist, adds a hook to the gateway's receiver, moves the token, hook secret and key
    /// straight into the gateway's secret store (or, with --secret-provider, through another of its secret providers),
    /// merges the cuate transport into the gateway's config after a dated
    /// backup, and sends a test delivery. Prints the plan; changes nothing without --apply.
    #[command(visible_alias = "adopt")]
    Connect {
        /// The Mac, as ssh reaches it: user@host or a Host from the ssh config.
        #[arg(long)]
        host: String,
        /// The gateway container's name. Found by its image when there is only one.
        #[arg(long)]
        gateway: Option<String>,
        /// The gateway's https address as the Mac reaches it, such as https://<the gateway's tailnet name>; Cuate
        /// delivers to its iMessage receiver there.
        #[arg(long, value_name = "URL")]
        gateway_url: String,
        /// The Cuate server's https address as the gateway reaches it. Its tailnet address when omitted.
        #[arg(long, value_name = "URL")]
        url: Option<String>,
        /// The chats the token may read and send in, comma-separated or repeated.
        #[arg(long, value_name = "CHATS", required = true, value_delimiter = ',')]
        allow: Vec<String>,
        /// The data folder of the server to use, when the Mac runs more than one.
        #[arg(long, value_name = "DIR")]
        data: Option<String>,
        /// The install root of the server to use, when the Mac runs more than one.
        #[arg(long, value_name = "ROOT")]
        install_root: Option<String>,
        /// Restart the gateway after the change. Without it the gateway is never restarted, and the output says
        /// whether it needs to be.
        #[arg(long)]
        restart: bool,
        /// Write the token, the hook secret and the key through this secret provider of the gateway's
        /// (secrets.providers.ALIAS), such as onepassword, with the gateway's secrets put, instead of its secret
        /// store; the config's references name it. Needs a Núcleo with secrets put.
        #[arg(long, value_name = "ALIAS")]
        secret_provider: Option<String>,
        /// Put this before each secret's name to make its id in the provider, such as Vault/Cuate/ for one
        /// 1Password item called Cuate in the vault Vault, with a field for each secret.
        #[arg(long, value_name = "PREFIX", requires = "secret_provider")]
        secret_id_prefix: Option<String>,
        /// Connect it, rather than only printing the plan.
        #[arg(long)]
        apply: bool,
    },
    /// Show both sides of the connection: the Cuate server as its own commands report it, Núcleo's token and hook
    /// there, and the gateway's transport and secret store entries. Exits 3 when a part is missing.
    Status {
        /// The gateway container's name. Found by its image when there is only one.
        #[arg(long)]
        gateway: Option<String>,
    },
    /// Take back what connect made, and nothing else: the transport goes back to what it was (after a dated
    /// backup), the secret store entries go, and Núcleo's hook and token are removed from the Cuate server, which
    /// keeps running. Prints the plan; changes nothing without --apply.
    Disconnect {
        /// The gateway container's name. Found by its image when there is only one.
        #[arg(long)]
        gateway: Option<String>,
        /// Restart the gateway after the change. Without it the gateway is never restarted.
        #[arg(long)]
        restart: bool,
        /// Disconnect it, rather than only printing the plan.
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Subcommand)]
enum SecretAction {
    /// Name the entries in the gateway's secret store and their kinds, never showing a value.
    List {
        /// The gateway container's name. Found by its image when there is only one.
        #[arg(long)]
        container: Option<String>,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Store one value in the gateway's secret store, read from standard input with --apply; the gateway uses it
    /// without a restart. Prints the plan; changes nothing without --apply.
    Set {
        name: String,
        /// A write-only credential, or a setting the store will show.
        #[arg(long, default_value = "secret", value_parser = secrets::KINDS)]
        kind: String,
        /// The gateway container's name. Found by its image when there is only one.
        #[arg(long)]
        container: Option<String>,
        /// Store it, rather than only printing the plan.
        #[arg(long)]
        apply: bool,
    },
    /// Import dotenv NAME=value lines from a file, or standard input with -. Each entry keeps its kind; a new one is
    /// a secret when its name ends like a credential's (_API_KEY, _TOKEN, _PASSWORD, _SECRET). Prints the plan;
    /// changes nothing without --apply.
    Import {
        file: std::path::PathBuf,
        /// Give every imported entry this kind.
        #[arg(long, value_parser = secrets::KINDS)]
        kind: Option<String>,
        /// The gateway container's name. Found by its image when there is only one.
        #[arg(long)]
        container: Option<String>,
        /// Import, rather than only printing the plan.
        #[arg(long)]
        apply: bool,
    },
    /// Remove entries from the gateway's secret store. Prints the plan; changes nothing without --apply.
    Rm {
        #[arg(required = true)]
        names: Vec<String>,
        /// The gateway container's name. Found by its image when there is only one.
        #[arg(long)]
        container: Option<String>,
        /// Remove them, rather than only printing the plan.
        #[arg(long)]
        apply: bool,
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
            Command::Env { action: EnvAction::Set { name, from, roll } } if roll.detach => {
                Some(name.is_some() || from.as_deref() == Some(Path::new("-")))
            }
            Command::Env { action: EnvAction::Unset { roll, .. } } if roll.detach => Some(false),
            _ => None,
        }
    }

    fn run_id(&self) -> Option<&str> {
        match self {
            Command::Update { run_id, .. } | Command::Rollback { run_id, .. } => run_id.as_deref(),
            Command::Env { action: EnvAction::Set { roll, .. } | EnvAction::Unset { roll, .. } } => {
                roll.run_id.as_deref()
            }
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
        Command::Install { version, channel, image, listen, port, name, volume, stop_timeout, apply } => {
            let channel = channel.unwrap_or_default();
            let image = match (image, version) {
                (Some(image), _) => image,
                (None, Some(version)) => release::image_for_version(release::DEFAULT_IMAGE_REPO, &version),
                (None, None) => release::newest_image(release::DEFAULT_RELEASES_REPO, channel)?,
            };
            let options = install::Options { channel, image, name, volume, listen, port, stop_timeout_s: stop_timeout };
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
            channel,
            image,
            build,
            build_args,
            container,
            health_deadline,
            soak,
            no_rollback,
            allow_downgrade,
            adopt,
            no_state_backup,
            env_file,
            spec,
            stop_timeout,
            apply,
            probe_model,
            ..
        } => {
            let spec = match &spec {
                Some(path) => Some(
                    spec::parse_compose(
                        &std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?,
                    )
                    .with_context(|| format!("reading {}", path.display()))?,
                ),
                None => None,
            };
            // The file names the gateway's image unless a flag names one.
            let image = image.or_else(|| match (&build, &version, &channel) {
                (None, None, None) => spec.as_ref().map(|s| s.gateway.image.clone()),
                _ => None,
            });
            let stop_timeout = stop_timeout.or(spec.as_ref().and_then(|s| s.gateway.stop_grace_seconds));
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
            // The channel an update follows: the one named, else the gateway's own from its label, else stable.
            let follows = match channel {
                Some(channel) => channel,
                None if image.is_some() => release::Channel::default(),
                None => {
                    use runtime::Runtime as _;
                    let name = gateway_name(&docker, container.clone()).await?;
                    docker
                        .container(&name)
                        .await?
                        .and_then(|c| c.labels.get(release::LABEL_CHANNEL).and_then(|l| release::Channel::parse(l)))
                        .unwrap_or_default()
                }
            };
            let release_image = |version: &Option<String>| match version {
                Some(version) => Ok(release::image_for_version(release::DEFAULT_IMAGE_REPO, version)),
                None => release::newest_image(release::DEFAULT_RELEASES_REPO, follows),
            };
            // The newest release the channel chose, when the channel chose one; the plan names it.
            let mut from_channel = None;
            let image = match (build, image) {
                (Some(dir), _) => {
                    let mut args = build::parse_args(&build_args)?;
                    if build::declares_arg(&dir, build::NUCLEO_IMAGE_ARG)?
                        && !args.contains_key(build::NUCLEO_IMAGE_ARG)
                    {
                        let base = release_image(&version)?;
                        if version.is_none() {
                            from_channel = Some(base.clone());
                        }
                        args.insert(build::NUCLEO_IMAGE_ARG.into(), base);
                    } else if version.is_some() {
                        anyhow::bail!(
                            "--version with --build needs a Dockerfile that declares ARG {0}, or --build-arg {0}=...",
                            build::NUCLEO_IMAGE_ARG
                        );
                    }
                    println!("Building {}", dir.display());
                    let tag = build::build(&docker, &dir, &args, &mut |line| println!("  {line}")).await?;
                    println!("Built {tag}");
                    println!();
                    tag
                }
                (None, Some(image)) => image,
                (None, None) => {
                    let image = release_image(&version)?;
                    if version.is_none() {
                        from_channel = Some(image.clone());
                    }
                    image
                }
            };
            let options = update::UpdateOptions {
                container,
                image,
                health_deadline: std::time::Duration::from_secs(health_deadline),
                soak: std::time::Duration::from_secs(soak),
                auto_rollback: !no_rollback,
                allow_downgrade,
                adopt,
                state_backup: !no_state_backup,
                env,
                unset: vec![],
                channel: channel.or(from_channel.as_ref().map(|_| follows)),
                stop_timeout_s: stop_timeout,
                spec,
            };
            if !apply {
                let prepared = update::prepare(&docker, &options).await?;
                let mut steps = update::plan_update(&prepared, &options);
                if let Some(newest) = &from_channel {
                    steps.insert(0, format!("Follow the {follows} channel, whose newest release is {newest}"));
                }
                steps.extend(probe_step(probe_model.as_deref()));
                print_plan("update", "update", &steps);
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
            probe(&docker, options.container, probe_model.as_deref()).await;
            Ok(ExitCode::SUCCESS)
        }
        Command::Rollback { container, health_deadline, apply, probe_model, .. } => {
            let docker = docker::DockerRuntime::connect().await?;
            let plan = update::prepare_rollback(&docker, container.as_deref()).await?;
            if !apply {
                let mut steps = update::plan_rollback(&plan);
                steps.extend(probe_step(probe_model.as_deref()));
                print_plan("rollback", "roll back", &steps);
                return Ok(ExitCode::SUCCESS);
            }
            let deadline = std::time::Duration::from_secs(health_deadline);
            update::apply_rollback(&docker, &plan, deadline, &mut |line| println!("{line}")).await?;
            println!();
            println!("Rolled back.");
            probe(&docker, container, probe_model.as_deref()).await;
            Ok(ExitCode::SUCCESS)
        }
        Command::SelfUpdate { version, channel, apply } => {
            let root = runs::state_root().ok();
            let follows = channel.or_else(|| root.as_deref().and_then(self_update::saved_channel)).unwrap_or_default();
            let plan = self_update::plan(version.as_deref(), follows)?;
            if let (Some(channel), Some(root), true) = (channel, root.as_deref(), apply) {
                self_update::save_channel(root, channel)?;
            }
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
        Command::Env { action } => env_command(action).await,
        Command::Secret { action } => secret_command(action).await,
        Command::Cuate { action } => cuate_command(action).await,
        Command::Spec { container, format } => {
            let docker = docker::DockerRuntime::connect().await?;
            let name = gateway_name(&docker, container).await?;
            let (gateway, sidecars) = spec::read(&docker, &name).await?;
            print!(
                "{}",
                match format {
                    spec::Format::Compose => spec::compose(&gateway, &sidecars)?,
                    spec::Format::Kubernetes => spec::kubernetes(&gateway, &sidecars)?,
                }
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::Connect { container, url } => {
            let docker = docker::DockerRuntime::connect().await?;
            let name = gateway_name(&docker, container).await?;
            connect::run(&docker, &name, url.as_deref()).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Token { container } => {
            let docker = docker::DockerRuntime::connect().await?;
            println!("{}", install::token(&docker, container.as_deref()).await?);
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// The plan's last step when a model probe is asked for.
fn probe_step(model: Option<&str>) -> Option<String> {
    let which = match model? {
        "" => "the default model".to_string(),
        model => model.to_string(),
    };
    Some(format!("Then ask {which} for one answer through the gateway; a failure is a warning, not a rollback"))
}

/// Runs the model probe when it is asked for, and reports it. Never fails: a provider can be down for reasons no
/// release causes.
async fn probe(docker: &docker::DockerRuntime, container: Option<String>, model: Option<&str>) {
    let Some(model) = model else { return };
    let name = match gateway_name(docker, container).await {
        Ok(name) => name,
        Err(err) => return println!("Warning: model probe skipped: {err:#}"),
    };
    match update::probe_model(docker, &name, Some(model).filter(|m| !m.is_empty())).await {
        Ok(said) => println!("Model probe: {said}"),
        Err(said) => println!("Warning: model probe failed: {said}"),
    }
}

/// The named container, or the only gateway there is.
async fn gateway_name(docker: &docker::DockerRuntime, container: Option<String>) -> anyhow::Result<String> {
    match container {
        Some(name) => Ok(name),
        None => status::find_the_gateway(docker).await,
    }
}

/// A file's text, or standard input's with `-`.
fn read_text(path: &Path) -> anyhow::Result<String> {
    if path.as_os_str() == "-" {
        std::io::read_to_string(std::io::stdin()).context("reading standard input")
    } else {
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))
    }
}

/// One value from standard input, without the newline that ends it.
fn read_value() -> anyhow::Result<String> {
    let text = std::io::read_to_string(std::io::stdin()).context("reading the value from standard input")?;
    let text = text.strip_suffix('\n').unwrap_or(&text);
    Ok(text.strip_suffix('\r').unwrap_or(text).to_string())
}

async fn env_command(action: EnvAction) -> anyhow::Result<ExitCode> {
    use runtime::Runtime as _;
    let docker = docker::DockerRuntime::connect().await?;
    let (env, unset, roll) = match action {
        EnvAction::List { container, json } => {
            let names = docker.env_names(&gateway_name(&docker, container).await?).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&names)?);
            } else {
                for n in &names {
                    println!("{}{}", n.name, if n.from_image { "  (from the image)" } else { "" });
                }
            }
            return Ok(ExitCode::SUCCESS);
        }
        EnvAction::Set { name, from, roll } => {
            let env = match (name, from) {
                (Some(name), _) => {
                    if !update::is_env_name(&name) {
                        anyhow::bail!("{name:?} is not a variable name");
                    }
                    // A plan names the variable; only --apply reads its value.
                    let value = if roll.apply { read_value()? } else { String::new() };
                    std::collections::BTreeMap::from([(name, value)])
                }
                (None, Some(path)) => update::parse_env(&read_text(&path)?)?,
                (None, None) => anyhow::bail!("name a variable, or pass --from"),
            };
            (env, vec![], roll)
        }
        EnvAction::Unset { names, roll } => (Default::default(), names, roll),
    };
    let container = gateway_name(&docker, roll.container).await?;
    let image =
        docker.container(&container).await?.with_context(|| format!("there is no container named {container}"))?.image;
    let options = update::UpdateOptions {
        container: Some(container.clone()),
        image,
        health_deadline: std::time::Duration::from_secs(roll.health_deadline),
        soak: std::time::Duration::from_secs(roll.soak),
        auto_rollback: !roll.no_rollback,
        allow_downgrade: false,
        adopt: roll.adopt,
        state_backup: !roll.no_state_backup,
        env,
        unset,
        channel: None,
        stop_timeout_s: None,
        spec: None,
    };
    if !roll.apply {
        let prepared = update::prepare(&docker, &options).await?;
        print_plan("env", "change the environment", &update::plan_update(&prepared, &options));
        return Ok(ExitCode::SUCCESS);
    }
    update::apply_update(&docker, &options, &mut |line| println!("{line}")).await?;
    println!();
    println!(
        "Recreated {container} with the new environment. nucleoctl rollback returns to the old container and its environment."
    );
    Ok(ExitCode::SUCCESS)
}

async fn secret_command(action: SecretAction) -> anyhow::Result<ExitCode> {
    let docker = docker::DockerRuntime::connect().await?;
    match action {
        SecretAction::List { container, json } => {
            let entries = secrets::list(&docker, &gateway_name(&docker, container).await?).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&entries)?);
            } else {
                print!("{}", secrets::render(&entries));
            }
        }
        SecretAction::Set { name, kind, container, apply } => {
            secrets::check_name(&name)?;
            let gateway = gateway_name(&docker, container).await?;
            if !apply {
                print_plan(
                    "secret set",
                    "store it",
                    &[format!(
                        "Read {name}'s value from standard input and store it as a {kind} in {gateway}'s secret store, which the gateway uses without a restart"
                    )],
                );
                return Ok(ExitCode::SUCCESS);
            }
            secrets::set(&docker, &gateway, &name, &kind, read_value()?.as_bytes()).await?;
            println!("Stored {name} in {gateway}'s secret store.");
        }
        SecretAction::Import { file, kind, container, apply } => {
            let text = read_text(&file)?;
            let names = secrets::names_in(&text);
            if names.is_empty() {
                anyhow::bail!("{} sets nothing", file.display());
            }
            let gateway = gateway_name(&docker, container).await?;
            if !apply {
                print_plan(
                    "secret import",
                    "import them",
                    &[format!("Import {} into {gateway}'s secret store", names.join(", "))],
                );
                return Ok(ExitCode::SUCCESS);
            }
            secrets::import(&docker, &gateway, text.as_bytes(), kind.as_deref()).await?;
            println!("Imported {} into {gateway}'s secret store.", names.join(", "));
        }
        SecretAction::Rm { names, container, apply } => {
            let gateway = gateway_name(&docker, container).await?;
            if !apply {
                print_plan(
                    "secret rm",
                    "remove them",
                    &[format!("Remove {} from {gateway}'s secret store", names.join(", "))],
                );
                return Ok(ExitCode::SUCCESS);
            }
            secrets::remove(&docker, &gateway, &names).await?;
            println!("Removed {} from {gateway}'s secret store.", names.join(", "));
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn cuate_command(action: CuateAction) -> anyhow::Result<ExitCode> {
    let say = &mut |line: &str| println!("{line}");
    let now = || runs::utc_stamp(std::time::SystemTime::now());
    match action {
        CuateAction::Install { host, release, version, data, install_root, checkout, tailscale, apply } => {
            let mac = ssh::Ssh::new(&host)?;
            let options = cuate::Install { release, version, data, install_root, checkout, tailscale, apply };
            cuate::install(&mac, &options, say)?;
        }
        CuateAction::Connect {
            host,
            gateway,
            gateway_url,
            url,
            allow,
            data,
            install_root,
            restart,
            secret_provider,
            secret_id_prefix,
            apply,
        } => {
            let mac = ssh::Ssh::new(&host)?;
            let docker = docker::DockerRuntime::connect().await?;
            let name = gateway_name(&docker, gateway).await?;
            let gateway = cuate::DockerGateway::open(&docker, &name).await?;
            let secret_provider = secret_provider
                .map(|alias| cuate::SecretChoice { alias, id_prefix: secret_id_prefix.unwrap_or_default() });
            let options = cuate::Connect {
                gateway_url,
                url,
                allow,
                data,
                install_root,
                restart,
                apply,
                now: now()?,
                secret_provider,
            };
            cuate::connect(&mac, &gateway, &runs::state_root()?, &options, say).await?;
        }
        CuateAction::Status { gateway } => {
            let docker = docker::DockerRuntime::connect().await?;
            let name = gateway_name(&docker, gateway).await?;
            let record = cuate::read_record(&runs::state_root()?, &name)?
                .with_context(|| format!("nucleoctl has not connected {name} to a Cuate server"))?;
            let mac = ssh::Ssh::new(&record.host)?;
            let gateway = cuate::DockerGateway::open(&docker, &name).await?;
            if !cuate::status(&mac, &gateway, &record, say).await? {
                return Ok(ExitCode::from(3));
            }
        }
        CuateAction::Disconnect { gateway, restart, apply } => {
            let docker = docker::DockerRuntime::connect().await?;
            let name = gateway_name(&docker, gateway).await?;
            let root = runs::state_root()?;
            let record = cuate::read_record(&root, &name)?
                .with_context(|| format!("nucleoctl has not connected {name} to a Cuate server"))?;
            let mac = ssh::Ssh::new(&record.host)?;
            let gateway = cuate::DockerGateway::open(&docker, &name).await?;
            let options = cuate::Disconnect { restart, apply, now: now()? };
            cuate::disconnect(&mac, &gateway, &root, &options, say).await?;
        }
    }
    Ok(ExitCode::SUCCESS)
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
