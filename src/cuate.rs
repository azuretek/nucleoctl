//! `nucleoctl cuate`: a Cuate server on a Mac as a Núcleo gateway's iMessage transport.
//!
//! nucleoctl never does Cuate's work itself. Every change on the Mac is one of Cuate's own commands, run over ssh,
//! and everything it learns about the server comes from Cuate's own answers (`service status`, `doctor`, `help`,
//! `token list`, `hooks list`, its health route and its event list) or from the LaunchAgent Cuate wrote. A server
//! that already runs is adopted as it is: its version, data folder, sending switch, update settings, tokens and
//! other hooks are read and never changed.
//!
//! A Cuate token, hook secret or hook key travels only on a standard output or input: out of Cuate's command,
//! through this process's memory, and into the gateway's secret store, or, with `--secret-provider`, through the
//! gateway's `secrets put` into that provider, such as a vault. It is never in an argument, a log, this
//! command's output or a file on disk. The gateway's config is merged, never replaced, after a dated copy of it is
//! kept beside it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::runtime::{RunOutput, Runtime};

/// The LaunchAgent label of Cuate's server, from Cuate's `core/spec/naming.json`. A second install root on the same
/// Mac adds a suffix to it.
pub const SERVER_LABEL: &str = "com.azuretek.cuate.server";
/// Where `install` clones Cuate from when the Mac has no checkout yet.
pub const REPOSITORY: &str = "https://github.com/azuretek/cuate";
/// The checkout `install` uses, or makes, on the Mac.
pub const DEFAULT_CHECKOUT: &str = "~/cuate";
/// The path on the gateway's origin that receives Cuate's hook deliveries, as Núcleo's
/// `docs/channels/imessage/cuate.md` names it.
pub const HOOK_PATH: &str = "/webhooks/imessage/cuate";
/// The events Núcleo's iMessage channel needs from Cuate.
pub const HOOK_EVENTS: [&str; 3] = ["message.new", "message.edited", "reaction"];
/// The token scope Cuate gives an assistant: it reads and sends only in the chats its allowlist names.
pub const SCOPE: &str = "agent";
/// The Núcleo release whose gateway has `secrets put`, which `--secret-provider` needs.
pub const SECRETS_PUT_NUCLEO: &str = "0.0.1-dev.190";
/// The Núcleo release whose `secrets put` writes through a manual exec provider's own `write` command, which
/// `--secret-provider` needs to name such a provider.
pub const MANUAL_EXEC_WRITE_NUCLEO: &str = "0.0.1-dev.191";
/// The secret store entries the gateway's config refers to.
pub const TOKEN_SECRET: &str = "CUATE_TOKEN";
pub const HOOK_SECRET: &str = "CUATE_HOOK_SECRET";
pub const HOOK_KEY: &str = "CUATE_HOOK_KEY";
/// The `hooks add` option that binds a hook to an agent token's allowlist, so it delivers only events from the chats
/// that token may use. Cuate's `help` prints it on a `hooks add` line of its own.
pub const HOOK_ALLOWLIST_FLAG: &str = "--allowlist-of";
/// Stands for the new token's id in a plan, before `token create` has printed it.
const TOKEN_ID_PLACEHOLDER: &str = "TOKEN_ID";
/// The first Cuate release whose tokens have the agent scope and whose `hooks add` takes `--allowlist-of`, once one
/// is published. Both arrived in one change, azuretek/cuate#553.
pub const AGENT_RELEASE: Option<&str> = None;

const QUICK: Duration = Duration::from_secs(60);
const SLOW: Duration = Duration::from_secs(180);
const LONG: Duration = Duration::from_secs(900);

/// The Mac, reached by one program and its arguments at a time.
pub trait Remote {
    /// The destination, as the user named it.
    fn host(&self) -> &str;
    /// Runs one program with its arguments on the Mac, with `input` on its standard input. An argument never
    /// carries a secret: a secret travels on standard input or output only.
    fn run(&self, argv: &[String], input: Option<&[u8]>, timeout: Duration) -> anyhow::Result<RunOutput>;
}

fn strings(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| w.to_string()).collect()
}

/// How to run Cuate's command line on the Mac for one server: its Node, its `server/src/main.js`, and the data
/// folder and install root it works on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cli {
    pub node: String,
    pub main: String,
    pub data: Option<String>,
    pub install_root: Option<String>,
}

impl Cli {
    fn argv(&self, words: &[&str], root: bool, handoff: &[&str]) -> Vec<String> {
        let mut argv = vec![self.node.clone(), self.main.clone()];
        argv.extend(strings(words));
        if let Some(data) = &self.data {
            argv.extend(["--data".to_string(), data.clone()]);
        }
        if let (true, Some(root)) = (root, &self.install_root) {
            argv.extend(["--install-root".to_string(), root.clone()]);
        }
        if !handoff.is_empty() {
            argv.push("--".into());
            argv.extend(strings(handoff));
        }
        argv
    }

    /// A Cuate command on this server's data folder.
    pub fn command(&self, words: &[&str]) -> Vec<String> {
        self.argv(words, false, &[])
    }

    /// A `service` command, which also names the install root.
    pub fn service(&self, words: &[&str]) -> Vec<String> {
        self.argv(words, true, &[])
    }

    /// `token create`, handing the new token to `handoff` on its standard input.
    pub fn handing_to(&self, words: &[&str], handoff: &[&str]) -> Vec<String> {
        self.argv(words, false, handoff)
    }

    /// Cuate's API description, beside the server's code, where its event names are listed.
    fn api_spec(&self) -> Option<String> {
        self.main.strip_suffix("server/src/main.js").map(|root| format!("{root}core/spec/api.json"))
    }
}

/// A command line as a person would type it, for a plan. No argument ever holds a secret.
pub fn shown(argv: &[String]) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "_./:,=@%+-~".contains(c);
    argv.iter()
        .map(
            |a| {
                if !a.is_empty() && a.chars().all(safe) { a.clone() } else { format!("'{}'", a.replace('\'', "'\\''")) }
            },
        )
        .collect::<Vec<_>>()
        .join(" ")
}

/// A Cuate server's LaunchAgent: its label, and how to run Cuate's commands for it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Service {
    pub label: String,
    pub cli: Cli,
}

/// Every Cuate server LaunchAgent in the Mac user's LaunchAgents folder, read with `plutil`, which only reads.
pub fn find_services(remote: &dyn Remote) -> anyhow::Result<Vec<Service>> {
    let script = format!(
        "for f in \"$HOME\"/Library/LaunchAgents/{SERVER_LABEL}*.plist; do [ -f \"$f\" ] || continue; \
         plutil -convert json -o - \"$f\" || exit 1; echo; done"
    );
    let out = remote.run(&strings(&["/bin/sh", "-c", &script]), None, QUICK)?;
    if out.code != 0 {
        bail!("reading the LaunchAgents on {} failed (exit {}): {}", remote.host(), out.code, out.stderr.trim());
    }
    out.stdout.lines().filter(|l| !l.trim().is_empty()).map(parse_agent).collect()
}

/// A LaunchAgent as `plutil` prints it: Cuate writes `node main.js run --data DIR` into it.
fn parse_agent(text: &str) -> anyhow::Result<Service> {
    let agent: Value = serde_json::from_str(text).context("reading a Cuate LaunchAgent")?;
    let label = agent["Label"].as_str().context("a Cuate LaunchAgent has no Label")?.to_string();
    let args: Vec<&str> = agent["ProgramArguments"]
        .as_array()
        .with_context(|| format!("the LaunchAgent {label} has no ProgramArguments"))?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    if args.len() < 2 || !args[1].ends_with("server/src/main.js") {
        bail!("the LaunchAgent {label} does not run Cuate's server/src/main.js");
    }
    let data = args.iter().position(|a| *a == "--data").and_then(|i| args.get(i + 1)).map(|d| d.to_string());
    let install_root = args[1].strip_suffix("/current/server/src/main.js").map(str::to_string);
    Ok(Service { label, cli: Cli { node: args[0].to_string(), main: args[1].to_string(), data, install_root } })
}

/// The one service the user means: the one running that data folder or install root, or the only one there is.
fn pick(host: &str, found: Vec<Service>, data: Option<&str>, install_root: Option<&str>) -> anyhow::Result<Service> {
    let matching: Vec<Service> = found
        .iter()
        .filter(|s| data.is_none_or(|d| s.cli.data.as_deref() == Some(d)))
        .filter(|s| install_root.is_none_or(|r| s.cli.install_root.as_deref() == Some(r)))
        .cloned()
        .collect();
    match matching.len() {
        1 => Ok(matching.into_iter().next().unwrap()),
        0 if found.is_empty() => bail!(
            "no Cuate server runs on {host}: there is no {SERVER_LABEL} LaunchAgent. nucleoctl cuate install --host \
             {host} sets one up"
        ),
        0 => bail!("no Cuate server on {host} runs that data folder or install root; it runs {}", list(&found)),
        _ => bail!(
            "{host} runs more than one Cuate server ({}); pass --data or --install-root to pick one",
            list(&matching)
        ),
    }
}

fn list(services: &[Service]) -> String {
    services
        .iter()
        .map(|s| format!("{} with data {}", s.label, s.cli.data.as_deref().unwrap_or("at its default")))
        .collect::<Vec<_>>()
        .join("; ")
}

/// What Cuate's own commands say about a running server.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Observed {
    /// launchd has the LaunchAgent loaded and running.
    pub running: bool,
    /// The server answers on its loopback port.
    pub answers: bool,
    pub port: Option<u16>,
    /// The sending switch the running server started with.
    pub sending: Option<bool>,
    /// The installed release, for a server run from an install root.
    pub installed: Option<String>,
    /// `on` or `paused`, for a server run from an install root.
    pub updates: Option<String>,
    /// The server's tailnet address, when `service install --tailscale` published it.
    pub tailnet: Option<String>,
    pub version: Option<String>,
    pub commit: Option<String>,
    pub doctor_ok: bool,
    pub doctor_failures: Vec<String>,
}

/// Reads `service status`'s lines: each starts with a six-character verdict, `ok    `, `warn  ` or `fail  `.
pub fn parse_status(text: &str, label: &str, seen: &mut Observed) {
    for line in text.lines() {
        let ok = line.starts_with("ok ");
        let body = line.get(6..).unwrap_or("").trim_end();
        if let Some(rest) = body.strip_prefix(label).and_then(|r| r.strip_prefix(": ")) {
            seen.running = ok && rest.starts_with("running");
        } else if let Some(rest) = body.strip_prefix("127.0.0.1:") {
            seen.port = rest.split_whitespace().next().and_then(|p| p.parse().ok());
            seen.answers = ok && rest.ends_with(" answers");
        } else if let Some(rest) = body.strip_prefix("the server started with sending ") {
            seen.sending = Some(rest.starts_with("on"));
        } else if let Some(rest) = body.strip_prefix("installed ") {
            seen.installed = rest.split_whitespace().next().map(str::to_string);
            seen.updates = Some(if rest.contains(", updates paused") { "paused" } else { "on" }.into());
        } else if let Some(rest) = body.strip_prefix("tailnet: ") {
            seen.tailnet = Some(rest.trim().to_string());
        }
    }
}

/// Reads the server as it runs, with Cuate's own commands, changing nothing.
pub fn observe(remote: &dyn Remote, service: &Service) -> anyhow::Result<Observed> {
    let mut seen = Observed::default();
    let status = remote.run(&service.cli.service(&["service", "status"]), None, QUICK)?;
    parse_status(&status.stdout, &service.label, &mut seen);
    if let Some(port) = seen.port {
        // The health route needs no token and names the version and commit the server runs.
        let url = format!("http://127.0.0.1:{port}/healthz");
        let health = remote.run(&strings(&["curl", "-fsS", "--max-time", "10", &url]), None, QUICK)?;
        if let Ok(health) = serde_json::from_str::<Value>(health.stdout.trim()) {
            seen.version = health["version"].as_str().map(str::to_string);
            seen.commit = health["commit"].as_str().map(str::to_string);
        }
    }
    let doctor = remote.run(&service.cli.command(&["doctor"]), None, SLOW)?;
    seen.doctor_ok = doctor.code == 0;
    seen.doctor_failures =
        doctor.stdout.lines().filter_map(|l| l.strip_prefix("fail")).map(|l| l.trim().to_string()).collect();
    if !seen.doctor_ok && seen.doctor_failures.is_empty() {
        seen.doctor_failures.push(format!("exit {}: {}", doctor.code, doctor.stderr.trim()));
    }
    Ok(seen)
}

/// The adopt report: what was found, as it is.
pub fn describe(host: &str, service: &Service, seen: &Observed) -> Vec<String> {
    let yes = |b: bool| if b { "yes" } else { "no" };
    vec![
        format!("Cuate server {} on {host}", service.label),
        format!("  Code       {}", service.cli.main),
        format!("  Data       {}", service.cli.data.as_deref().unwrap_or("the default data folder")),
        format!(
            "  Version    {}{}",
            seen.version.as_deref().unwrap_or("unknown"),
            seen.commit.as_deref().map(|c| format!(" ({c})")).unwrap_or_default()
        ),
        format!(
            "  Running    {}, answering {}",
            yes(seen.running),
            seen.port.map(|p| format!("on 127.0.0.1:{p}: {}", yes(seen.answers))).unwrap_or_else(|| "no".into())
        ),
        format!(
            "  Sending    {}",
            match seen.sending {
                Some(true) => "on",
                Some(false) => "off",
                None => "unknown",
            }
        ),
        format!(
            "  Updates    {}",
            match (&seen.installed, &seen.updates) {
                (Some(v), Some(u)) => format!("installed release {v}, automatic updates {u}"),
                _ => "a checkout, updated by hand with service update".into(),
            }
        ),
        format!("  Tailnet    {}", seen.tailnet.as_deref().unwrap_or("not published")),
        format!(
            "  Doctor     {}",
            if seen.doctor_ok { "passed".to_string() } else { format!("failed: {}", seen.doctor_failures.join("; ")) }
        ),
    ]
}

/// What this server's Cuate can do for Núcleo, from its own help and its own event list.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Capabilities {
    pub scopes: Vec<String>,
    /// The `token create` option that limits a token to an allowlist of chats.
    pub allow_flag: Option<String>,
    /// `hooks add` takes `--allowlist-of`. A Cuate without it ignores the option and adds a hook that hears every
    /// chat, so it is read from `help` rather than tried.
    pub hook_allowlist: bool,
    pub events: Vec<String>,
}

pub fn parse_help(help: &str) -> (Vec<String>, Option<String>) {
    let mut scopes = vec![];
    let mut allow = None;
    for line in help.lines().filter(|l| l.contains("token create")) {
        if let Some(rest) = line.split("--scope ").nth(1) {
            let list = rest.split_whitespace().next().unwrap_or("");
            scopes.extend(list.split('|').map(str::to_string));
        }
        for word in line.split_whitespace() {
            let word = word.trim_start_matches('[');
            if word.starts_with("--allow") {
                let flag: String = word.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
                allow.get_or_insert(flag);
            }
        }
    }
    (scopes, allow)
}

/// Whether `help` names `--allowlist-of` on a `hooks add` line.
pub fn parse_hook_allowlist(help: &str) -> bool {
    help.lines()
        .filter(|l| l.contains("hooks add"))
        .any(|l| l.split_whitespace().any(|w| w.trim_start_matches('[') == HOOK_ALLOWLIST_FLAG))
}

pub fn capabilities(remote: &dyn Remote, cli: &Cli) -> anyhow::Result<Capabilities> {
    let help = remote.run(&cli.command(&["help"]), None, QUICK)?;
    let (scopes, allow_flag) = parse_help(&help.stdout);
    let hook_allowlist = parse_hook_allowlist(&help.stdout);
    let mut events = vec![];
    if let Some(spec) = cli.api_spec() {
        let script = "process.stdout.write(Object.keys(require(process.argv[1]).events).join(','))";
        let out = remote.run(&strings(&[cli.node.as_str(), "-e", script, spec.as_str()]), None, QUICK)?;
        if out.code == 0 {
            events = out.stdout.trim().split(',').filter(|e| !e.is_empty()).map(str::to_string).collect();
        }
    }
    Ok(Capabilities { scopes, allow_flag, hook_allowlist, events })
}

/// A server too old for Núcleo: which release is needed and the Cuate command that would update it. nucleoctl never
/// runs that command: the server is the user's to update.
fn too_old(host: &str, service: &Service, seen: &Observed, what: &str) -> anyhow::Error {
    let needed = match AGENT_RELEASE {
        Some(v) => format!("Cuate {v} or newer"),
        None => "a Cuate release with azuretek/cuate#553 (the agent token scope and hooks add --allowlist-of), and no \
                 published release has it yet"
            .into(),
    };
    let update = if service.cli.install_root.is_some() {
        shown(&service.cli.service(&["service", "update", "--release"]))
    } else {
        shown(&service.cli.service(&["service", "update"]))
    };
    anyhow!(
        "the Cuate server on {host} (version {}) {what}, so nothing was changed. Núcleo needs {needed}. Once there is \
         one, this command on the Mac updates the server: {update}. nucleoctl does not run it; the server is yours \
         to update. A token with the broader device scope is not used instead.",
        seen.version.as_deref().unwrap_or("unknown")
    )
}

/// What the gateway side of a connection needs: its config, read and merged, and its secret store.
#[allow(async_fn_in_trait)] // only ever used through generics, never as a trait object
pub trait Gateway {
    /// The gateway container's name.
    fn name(&self) -> &str;
    /// Where the config is, inside the gateway.
    fn config_path(&self) -> &str;
    async fn config(&self) -> anyhow::Result<Value>;
    /// Copies the config beside itself, under a name with this time in it, and returns the copy's path.
    async fn backup_config(&self, stamp: &str) -> anyhow::Result<String>;
    /// Merges a patch into the config: objects merge, anything else replaces, and `null` removes.
    async fn patch_config(&self, patch: &Value) -> anyhow::Result<()>;
    async fn secret_names(&self) -> anyhow::Result<Vec<String>>;
    async fn set_secret(&self, name: &str, value: &[u8]) -> anyhow::Result<()>;
    async fn remove_secrets(&self, names: &[String]) -> anyhow::Result<()>;
    /// Whether the gateway can write a secret through any of its secret providers (`secrets put`).
    async fn can_put_secret(&self) -> anyhow::Result<bool>;
    /// The Núcleo release the gateway runs, from its image's version label, when the image has one.
    async fn release(&self) -> anyhow::Result<Option<String>>;
    /// Writes one value through the gateway's secret provider `provider` as `id`, on standard input.
    async fn put_secret(&self, provider: &str, id: &str, value: &[u8]) -> anyhow::Result<()>;
    async fn restart(&self) -> anyhow::Result<()>;
}

/// A gateway in a container, reached through the runtime and the gateway's own CLI.
pub struct DockerGateway<'a, R: Runtime> {
    runtime: &'a R,
    name: String,
    config_path: String,
}

impl<'a, R: Runtime> DockerGateway<'a, R> {
    pub async fn open(runtime: &'a R, name: &str) -> anyhow::Result<Self> {
        let detail = runtime.container(name).await?.ok_or_else(|| anyhow!("there is no container named {name}"))?;
        let state = detail
            .volumes
            .iter()
            .find(|v| v.destination.ends_with("/.openclaw"))
            .ok_or_else(|| anyhow!("{name} has no state volume mounted at a .openclaw directory"))?;
        Ok(DockerGateway { runtime, name: name.into(), config_path: format!("{}/openclaw.json", state.destination) })
    }
}

impl<R: Runtime> Gateway for DockerGateway<'_, R> {
    fn name(&self) -> &str {
        &self.name
    }

    fn config_path(&self) -> &str {
        &self.config_path
    }

    async fn config(&self) -> anyhow::Result<Value> {
        let bytes = self.runtime.read_file(&self.name, &self.config_path).await?;
        serde_json::from_slice(&bytes).with_context(|| format!("reading {}'s config", self.name))
    }

    async fn backup_config(&self, stamp: &str) -> anyhow::Result<String> {
        let copy = format!("{}.nucleoctl-{stamp}.bak", self.config_path);
        let command = strings(&["cp", "-p", &self.config_path, &copy]);
        let out = self.runtime.exec(&self.name, &command, &[]).await?;
        if out.code != 0 {
            bail!("copying {}'s config failed (exit {}): {}", self.name, out.code, out.stderr.trim());
        }
        Ok(copy)
    }

    async fn patch_config(&self, patch: &Value) -> anyhow::Result<()> {
        let command = crate::install::cli(&["config", "patch", "--stdin"]);
        let out = self.runtime.exec_input(&self.name, &command, &serde_json::to_vec(patch)?).await?;
        if out.code != 0 {
            let said = if out.stderr.trim().is_empty() { out.stdout.trim() } else { out.stderr.trim() };
            bail!("merging into {}'s config failed (exit {}): {said}", self.name, out.code);
        }
        Ok(())
    }

    async fn secret_names(&self) -> anyhow::Result<Vec<String>> {
        Ok(crate::secrets::list(self.runtime, &self.name).await?.into_iter().map(|e| e.name).collect())
    }

    async fn set_secret(&self, name: &str, value: &[u8]) -> anyhow::Result<()> {
        crate::secrets::set(self.runtime, &self.name, name, "secret", value).await
    }

    async fn remove_secrets(&self, names: &[String]) -> anyhow::Result<()> {
        crate::secrets::remove(self.runtime, &self.name, names).await
    }

    async fn can_put_secret(&self) -> anyhow::Result<bool> {
        crate::secrets::can_put(self.runtime, &self.name).await
    }

    async fn release(&self) -> anyhow::Result<Option<String>> {
        let detail = self
            .runtime
            .container(&self.name)
            .await?
            .ok_or_else(|| anyhow!("there is no container named {}", self.name))?;
        Ok(detail.image_labels.get(crate::update::IMAGE_VERSION).cloned())
    }

    async fn put_secret(&self, provider: &str, id: &str, value: &[u8]) -> anyhow::Result<()> {
        crate::secrets::put(self.runtime, &self.name, provider, id, value).await
    }

    async fn restart(&self) -> anyhow::Result<()> {
        self.runtime.stop(&self.name).await?;
        self.runtime.start(&self.name).await?;
        crate::install::wait_healthy(self.runtime, &self.name, Duration::from_secs(300)).await
    }
}

/// What `connect` made, kept in nucleoctl's state folder so `status` and `disconnect` know it. It holds no secret.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub gateway: String,
    pub host: String,
    pub service: Service,
    /// The Cuate server's address the gateway uses.
    pub url: String,
    /// The gateway's receiver, where Cuate delivers.
    pub hook_url: String,
    pub token_id: String,
    pub hook_id: String,
    /// The secret store entries `connect` made, which `disconnect` removes.
    pub secrets: Vec<String>,
    /// The gateway's secret provider the three were written through; none for the secret store's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<SecretProvider>,
    /// `channels.imessage.transport` before `connect`, which `disconnect` puts back; `None` when it was unset.
    pub previous_transport: Option<String>,
    /// The copy of the gateway's config taken before `connect` changed it.
    pub backup: String,
    pub connected_at: String,
}

fn record_path(root: &Path, gateway: &str) -> anyhow::Result<PathBuf> {
    if gateway.is_empty() || gateway.contains(['/', '\\']) || gateway.starts_with('.') {
        bail!("{gateway:?} is not a container name");
    }
    Ok(root.join("cuate").join(format!("{gateway}.json")))
}

pub fn read_record(root: &Path, gateway: &str) -> anyhow::Result<Option<Record>> {
    let path = record_path(root, gateway)?;
    match std::fs::read(&path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes).with_context(|| format!("reading {}", path.display()))?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn write_record(root: &Path, record: &Record) -> anyhow::Result<PathBuf> {
    let path = record_path(root, &record.gateway)?;
    let dir = path.parent().context("the record has no folder")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(record)?).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

fn remove_record(root: &Path, gateway: &str) -> anyhow::Result<()> {
    let path = record_path(root, gateway)?;
    std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))
}

/// A reference to where `name` is kept: the secret store's default provider, or the chosen provider.
fn secret_ref(provider: Option<&SecretProvider>, name: &str) -> Value {
    match provider {
        None => json!({"source": "store", "provider": "default", "id": name}),
        Some(p) => json!({"source": p.source, "provider": p.alias, "id": p.id(name)}),
    }
}

/// `--secret-provider ALIAS` and `--secret-id-prefix PREFIX`: write the token, the hook secret and the key through
/// one of the gateway's secret providers instead of its secret store.
#[derive(Debug, Clone, PartialEq)]
pub struct SecretChoice {
    pub alias: String,
    pub id_prefix: String,
}

/// The gateway's secret provider the three secrets are written through, as the gateway's config names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretProvider {
    pub alias: String,
    /// The provider's source in the gateway's config, which each reference names: `store` or `exec`.
    pub source: String,
    /// Put before each secret's name to make its id in the provider.
    pub id_prefix: String,
}

impl SecretProvider {
    /// The id `name` has in the provider.
    pub fn id(&self, name: &str) -> String {
        format!("{}{name}", self.id_prefix)
    }

    /// A store provider's entries are taken back with the store's own commands; nucleoctl cannot remove what a
    /// vault keeps.
    pub fn removable(&self) -> bool {
        self.source == "store"
    }
}

/// Whether the gateway's config gives `alias` a manual exec provider with its own write command
/// (`secrets.providers.ALIAS.write.command`), which only the release [MANUAL_EXEC_WRITE_NUCLEO] names and later ones run.
fn writes_with_own_command(config: &Value, alias: &str) -> bool {
    let provider = config.pointer(&format!("/secrets/providers/{alias}"));
    provider.and_then(|p| p.get("source")).and_then(Value::as_str) == Some("exec")
        && provider.and_then(|p| p.get("pluginIntegration")).is_none()
        && provider.and_then(|p| p.pointer("/write/command")).and_then(Value::as_str).is_some_and(|c| !c.is_empty())
}

/// Which source the gateway's config gives `choice.alias`, refusing a provider the gateway reads but cannot write.
pub fn secret_provider(config: &Value, choice: &SecretChoice, gw: &str) -> anyhow::Result<SecretProvider> {
    let alias = choice.alias.as_str();
    let b = alias.as_bytes();
    if b.is_empty()
        || b.len() > 64
        || !b[0].is_ascii_lowercase()
        || !b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-')
    {
        bail!(
            "{alias:?} is not a secret provider alias; aliases are a small letter, then small letters, digits, - and _"
        );
    }
    let configured = config.pointer(&format!("/secrets/providers/{alias}"));
    let default_store = config.pointer("/secrets/defaults/store").and_then(Value::as_str).unwrap_or("default");
    let source = match configured.and_then(|p| p.get("source")).and_then(Value::as_str) {
        Some(source) => source,
        None if configured.is_none() && alias == default_store => "store",
        None => bail!(
            "{gw}'s config has no secret provider {alias} (secrets.providers.{alias}); add it first, or leave out \
             --secret-provider to use the secret store"
        ),
    };
    match source {
        "store" => {}
        "exec" if configured.and_then(|p| p.get("pluginIntegration")).is_some() => {}
        "exec" if writes_with_own_command(config, alias) => {}
        "exec" => bail!(
            "{alias} is a manual exec provider on {gw} with no write command: the gateway reads it with its command but \
             cannot write it. Declare one in secrets.providers.{alias}.write (Núcleo {MANUAL_EXEC_WRITE_NUCLEO} and \
             later), or use a plugin provider, such as onepassword, or a store provider"
        ),
        other => bail!(
            "{alias} is an {other} provider on {gw}, which the gateway reads but cannot write. Use a plugin provider, \
             such as onepassword, or a store provider"
        ),
    }
    let provider = SecretProvider { alias: alias.into(), source: source.into(), id_prefix: choice.id_prefix.clone() };
    if provider.removable() {
        for name in [TOKEN_SECRET, HOOK_SECRET, HOOK_KEY] {
            crate::secrets::check_name(&provider.id(name))?;
        }
    }
    Ok(provider)
}

/// The merge `connect` makes: the cuate transport and its block, every secret a reference to where it is kept.
pub fn connect_patch(url: &str, provider: Option<&SecretProvider>) -> Value {
    json!({"channels": {"imessage": {
        "transport": "cuate",
        "cuate": {
            "url": url,
            "tokenRef": secret_ref(provider, TOKEN_SECRET),
            "hook": {"secretRef": secret_ref(provider, HOOK_SECRET), "keyRef": secret_ref(provider, HOOK_KEY)},
            "catchUp": true,
        },
    }}})
}

/// The merge `disconnect` makes: the transport as it was, and no cuate block.
pub fn disconnect_patch(previous: Option<&str>) -> Value {
    json!({"channels": {"imessage": {"transport": previous, "cuate": null}}})
}

/// Whether the gateway applies a channel change by itself: it does unless its reload mode is off.
fn reloads_itself(config: &Value) -> bool {
    config.pointer("/gateway/reload/mode").and_then(Value::as_str) != Some("off")
}

fn restart_note(config: &Value, restart: bool, gateway: &str) -> String {
    if restart {
        format!("{gateway} is restarted, because --restart was passed.")
    } else if reloads_itself(config) {
        format!("No restart is needed: {gateway} applies a channel change by itself.")
    } else {
        format!(
            "A restart is needed: {gateway}'s gateway.reload.mode is off, so it uses the change only once it restarts. \
             Pass --restart, or restart it yourself."
        )
    }
}

fn say_plan(say: &mut dyn FnMut(&str), command: &str, verb: &str, steps: &[String], note: &str) {
    say(&format!("nucleoctl {command} will:"));
    for (i, step) in steps.iter().enumerate() {
        say(&format!("  {}. {step}", i + 1));
    }
    say(note);
    say(&format!("Nothing has changed. Run it again with --apply to {verb}."));
}

/// The gateway's receiver URL for Cuate's deliveries, on the gateway's origin. The receiver accepts a delivery only
/// from a tailnet or loopback address, so an origin anywhere else is refused before anything changes: Cuate would
/// deliver there, and every delivery would be turned away.
pub fn hook_url(gateway_url: &str) -> anyhow::Result<String> {
    let why = "the gateway's Cuate receiver accepts deliveries only from tailnet or loopback addresses, so \
               --gateway-url must be the gateway's origin on the tailnet (a .ts.net name, or an address in \
               100.64.0.0/10 or fd7a:115c:a1e0::/48) or on loopback";
    let Some((scheme, rest)) = gateway_url.split_once("://") else {
        bail!("{gateway_url} is not a URL: {why}");
    };
    let authority = rest.trim_end_matches('/');
    if authority.is_empty() || authority.contains(['/', '?', '#', '@']) {
        bail!("{gateway_url} is not an origin alone, and the receiver's path is fixed: {why}");
    }
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => match authority.rsplit_once(':') {
            Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) => host,
            _ => authority,
        },
    }
    .to_ascii_lowercase();
    let loopback = host == "localhost"
        || host.parse::<std::net::Ipv4Addr>().is_ok_and(|a| a.is_loopback())
        || host.parse::<std::net::Ipv6Addr>().is_ok_and(|a| a.is_loopback());
    let tailnet = (host.ends_with(".ts.net") && host.len() > ".ts.net".len())
        || host.parse::<std::net::Ipv4Addr>().is_ok_and(|a| a.octets()[0] == 100 && (a.octets()[1] & 0xc0) == 0x40)
        || host.parse::<std::net::Ipv6Addr>().is_ok_and(|a| a.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0]);
    match scheme {
        "https" if loopback || tailnet => {}
        "http" if loopback => {}
        "http" => bail!("{gateway_url} is plain http off loopback, which Cuate does not deliver to: {why}"),
        "https" => bail!("{host} is not a tailnet or loopback address: {why}"),
        _ => bail!("{gateway_url} is not an http or https URL: {why}"),
    }
    Ok(format!("{scheme}://{authority}{HOOK_PATH}"))
}

/// The handed-off token and its id, from `token create ... -- cat`: `cat` prints the token, then Cuate says it was
/// handed over. Nothing of the output is ever repeated in an error.
fn parse_handoff(stdout: &str) -> anyhow::Result<(String, String)> {
    let mut id = None;
    let mut other = vec![];
    for line in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        match line.strip_prefix("token ") {
            Some(rest) if line.ends_with("and not printed") => id = rest.split_whitespace().next().map(str::to_string),
            _ => other.push(line),
        }
    }
    match (id, other.as_slice()) {
        (Some(id), [token]) => Ok((id, token.to_string())),
        (Some(id), _) => Err(anyhow!("handed:{id}")),
        (None, _) => bail!("Cuate's answer to token create was not in the form nucleoctl reads"),
    }
}

/// The new hook's secret and key from `hooks add`, which shows them once. The key is kept as Cuate prints it after
/// `key`, `<kid> <key>`, which is the form the gateway's receiver reads. Nothing of the output is ever repeated.
fn parse_hook(stdout: &str) -> anyhow::Result<(String, String)> {
    let mut secret = None;
    let mut key = None;
    for line in stdout.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            ["secret", s] => secret = Some(s.to_string()),
            ["key", kid, k] => key = Some(format!("{kid} {k}")),
            _ => {}
        }
    }
    match (secret, key) {
        (Some(s), Some(k)) => Ok((s, k)),
        _ => bail!("Cuate's answer to hooks add did not hold a secret and a key in the form nucleoctl reads"),
    }
}

fn hook_ids(list: &str) -> Vec<String> {
    list.lines().filter_map(|l| l.split_whitespace().next()).filter(|w| *w != "no").map(str::to_string).collect()
}

fn checked(out: RunOutput, what: &str) -> anyhow::Result<RunOutput> {
    if out.code != 0 {
        let said = if out.stderr.trim().is_empty() { out.stdout.trim() } else { out.stderr.trim() };
        bail!("{what} failed (exit {}): {said}", out.code);
    }
    Ok(out)
}

/// `cuate install`'s options.
pub struct Install {
    pub release: bool,
    pub version: Option<String>,
    pub data: Option<String>,
    pub install_root: Option<String>,
    pub checkout: String,
    pub tailscale: bool,
    pub apply: bool,
}

/// Sets up a new Cuate server with Cuate's own commands: a checkout if there is none, `init`, `doctor` (stopping on
/// a failure), `service install`, then `service status`. Refuses when a Cuate server already runs there.
pub fn install(remote: &dyn Remote, o: &Install, say: &mut dyn FnMut(&str)) -> anyhow::Result<()> {
    let host = remote.host().to_string();
    let found = find_services(remote)?;
    if !found.is_empty() {
        let data =
            found[0].cli.data.as_deref().map(|d| format!(" --data {}", shown(&[d.to_string()]))).unwrap_or_default();
        bail!(
            "a Cuate server already runs on {host} ({}), so nothing was installed: install never sets up a second \
             one over it. Adopt it as it is with: nucleoctl cuate adopt --host {host}{data} --gateway-url URL --allow \
             CHATS",
            list(&found)
        );
    }
    let checkout = o.checkout.trim_end_matches('/').to_string();
    let main = format!("{checkout}/server/src/main.js");
    let cli =
        Cli { node: "node".into(), main: main.clone(), data: o.data.clone(), install_root: o.install_root.clone() };
    let has_checkout = remote.run(&strings(&["test", "-f", &main]), None, QUICK)?.code == 0;
    let clone = strings(&["git", "clone", "--depth", "1", REPOSITORY, &checkout]);
    let deps = strings(&["pnpm", "--dir", &checkout, "install", "--frozen-lockfile", "--prod", "--filter", "server"]);
    let init = cli.command(&["init"]);
    let doctor = cli.command(&["doctor"]);
    let mut words = vec!["service", "install"];
    if o.release || o.version.is_some() {
        words.push("--release");
    }
    if let Some(v) = &o.version {
        words.extend(["--version", v.as_str()]);
    }
    if o.tailscale {
        words.push("--tailscale");
    }
    let service = cli.service(&words);
    let status = cli.service(&["service", "status"]);

    let mut steps = vec![];
    if has_checkout {
        steps.push(format!("Use the Cuate checkout {checkout} on {host} as it is"));
    } else {
        steps.push(format!("Clone Cuate into {checkout} on {host}: {}", shown(&clone)));
        steps.push(format!("Install the server's one dependency: {}", shown(&deps)));
    }
    steps.push(format!(
        "Create the data folder and its config if there is none (engine imsg, port 7447, sending off): {}",
        shown(&init)
    ));
    steps.push(format!("Check the Mac, and stop here if a check fails: {}", shown(&doctor)));
    steps.push(format!(
        "Install the service, which runs it now, at every login and after a crash{}{}: {}",
        if o.release || o.version.is_some() { ", from a verified release" } else { ", from the checkout" },
        if o.tailscale { ", published on the Mac's tailnet name" } else { "" },
        shown(&service)
    ));
    steps.push(format!("Report the service: {}", shown(&status)));
    if !o.apply {
        say_plan(say, "cuate install", "install", &steps, "The gateway is not touched.");
        return Ok(());
    }

    if !has_checkout {
        say(&format!("Cloning Cuate into {checkout}"));
        checked(remote.run(&clone, None, LONG)?, "cloning Cuate")?;
        say("Installing the server's dependency");
        checked(remote.run(&deps, None, LONG)?, "installing the server's dependency")?;
    }
    for line in checked(remote.run(&init, None, QUICK)?, "init")?.stdout.lines() {
        say(line);
    }
    say("Checking the Mac with doctor");
    let checks = remote.run(&doctor, None, SLOW)?;
    for line in checks.stdout.lines() {
        say(&format!("  {line}"));
    }
    if checks.code != 0 {
        let failed: Vec<&str> = checks.stdout.lines().filter_map(|l| l.strip_prefix("fail")).map(str::trim).collect();
        bail!(
            "doctor found a problem on {host}, so the service was not installed: {}. Fix it, then run this again",
            if failed.is_empty() { checks.stderr.trim().to_string() } else { failed.join("; ") }
        );
    }
    say("Installing the service");
    let installed = remote.run(&service, None, LONG)?;
    for line in installed.stdout.lines() {
        say(&format!("  {line}"));
    }
    checked(installed, "service install")?;
    let report = remote.run(&status, None, QUICK)?;
    for line in report.stdout.lines() {
        say(&format!("  {line}"));
    }
    say("");
    say(&format!(
        "Cuate's server is installed on {host}. Next, connect a gateway to it: nucleoctl cuate connect --host {host} \
         --gateway-url URL --allow CHATS"
    ));
    Ok(())
}

/// `cuate connect`'s (and `cuate adopt`'s) options.
pub struct Connect {
    /// The gateway's https address as the Mac reaches it.
    pub gateway_url: String,
    /// The Cuate server's https address as the gateway reaches it; its tailnet name when omitted.
    pub url: Option<String>,
    /// The chats the token may read and send in.
    pub allow: Vec<String>,
    pub data: Option<String>,
    pub install_root: Option<String>,
    pub restart: bool,
    pub apply: bool,
    pub now: String,
    /// Where the three secrets go instead of the secret store, when given.
    pub secret_provider: Option<SecretChoice>,
}

/// What `connect` has made so far, so a failure partway takes it back.
#[derive(Default)]
struct Made {
    token: Option<String>,
    hook: Option<String>,
    /// Secret store entries, which can be removed.
    secrets: Vec<String>,
    /// Ids written through a provider nucleoctl cannot remove from, such as a vault.
    kept: Vec<String>,
}

/// Connects a gateway to the Cuate server that runs on the Mac, adopting it as it is.
pub async fn connect<G: Gateway>(
    remote: &dyn Remote,
    gateway: &G,
    root: &Path,
    o: &Connect,
    say: &mut dyn FnMut(&str),
) -> anyhow::Result<()> {
    let host = remote.host().to_string();
    let gw = gateway.name().to_string();
    if let Some(r) = read_record(root, &gw)? {
        bail!(
            "{gw} is already connected to the Cuate server on {}; nucleoctl cuate disconnect --gateway {gw} --apply \
             first",
            r.host
        );
    }
    let hook_url = hook_url(&o.gateway_url)?;
    if o.allow.is_empty() {
        bail!("name the chats Núcleo may use with --allow; an agent token is limited to an allowlist");
    }
    // Cuate trims each entry and refuses the whole token for an empty one, so that is caught here, before the Mac is
    // asked anything.
    let entries: Vec<&str> = o.allow.iter().map(|e| e.trim()).collect();
    if entries.iter().any(|e| e.is_empty()) {
        bail!(
            "an empty --allow entry was given (--allow a,,b or --allow ''); name each chat id, phone number or email \
             address"
        );
    }
    let service = pick(&host, find_services(remote)?, o.data.as_deref(), o.install_root.as_deref())?;
    let seen = observe(remote, &service)?;
    for line in describe(&host, &service, &seen) {
        say(&line);
    }
    if !seen.running || !seen.answers {
        bail!(
            "the Cuate server on {host} is not running and answering, so nothing was changed. nucleoctl adopts a \
             server as it runs and never starts or restarts it: run {} on the Mac to see why",
            shown(&service.cli.service(&["service", "status"]))
        );
    }
    if !seen.doctor_ok {
        bail!("doctor found a problem on {host}, so nothing was changed: {}", seen.doctor_failures.join("; "));
    }
    let caps = capabilities(remote, &service.cli)?;
    if !caps.scopes.iter().any(|s| s == SCOPE) {
        return Err(too_old(
            &host,
            &service,
            &seen,
            &format!("has no agent token scope (its scopes are {})", caps.scopes.join(", ")),
        ));
    }
    let Some(allow_flag) = caps.allow_flag.clone() else {
        return Err(too_old(&host, &service, &seen, "cannot limit a token to an allowlist of chats"));
    };
    if !caps.hook_allowlist {
        return Err(too_old(
            &host,
            &service,
            &seen,
            &format!("cannot bind a hook to a token's allowlist (hooks add {HOOK_ALLOWLIST_FLAG})"),
        ));
    }
    let missing: Vec<&str> = HOOK_EVENTS.iter().copied().filter(|e| !caps.events.iter().any(|x| x == e)).collect();
    if !missing.is_empty() {
        return Err(too_old(&host, &service, &seen, &format!("does not send the hook events {}", missing.join(", "))));
    }
    let url = match o.url.clone().or_else(|| seen.tailnet.clone()) {
        Some(url) if url.starts_with("https://") => url.trim_end_matches('/').to_string(),
        Some(url) => bail!("the Cuate server's address must be https, and {url} is not"),
        None => bail!(
            "the Cuate server on {host} is not published on its tailnet, so pass its https address with --url \
             (service install --tailscale publishes it)"
        ),
    };
    let id = format!("nucleo-{gw}");
    let hooks = checked(remote.run(&service.cli.command(&["hooks", "list"]), None, QUICK)?, "hooks list")?;
    if hook_ids(&hooks.stdout).contains(&id) {
        bail!(
            "the Cuate server on {host} already has a hook called {id}; remove it with hooks remove {id}, or disconnect"
        );
    }
    let config = gateway.config().await?;
    if config.pointer("/channels/imessage/cuate").is_some() {
        bail!("{gw}'s config already has a channels.imessage.cuate block; nucleoctl changes only one it made itself");
    }
    let previous = config.pointer("/channels/imessage/transport").and_then(Value::as_str).map(str::to_string);
    let provider = o.secret_provider.as_ref().map(|c| secret_provider(&config, c, &gw)).transpose()?;
    if provider.is_some() && !gateway.can_put_secret().await? {
        bail!(
            "{gw}'s Núcleo cannot write a secret through a provider, so nothing was changed: --secret-provider needs \
             its secrets put, which Núcleo {SECRETS_PUT_NUCLEO} and later have. Update the gateway first, or leave out \
             --secret-provider to keep the secrets in its secret store"
        );
    }
    if let Some(p) = &provider
        && writes_with_own_command(&config, &p.alias)
    {
        let release = gateway.release().await?;
        if !release.as_deref().is_some_and(|r| crate::update::at_least(r, MANUAL_EXEC_WRITE_NUCLEO)) {
            bail!(
                "{gw}'s Núcleo ({}) cannot run the write command of a manual exec provider, so nothing was changed: \
                 --secret-provider {} needs Núcleo {MANUAL_EXEC_WRITE_NUCLEO} or later. Update the gateway first, or use \
                 a plugin provider, such as onepassword, or a store provider",
                release.as_deref().unwrap_or("an unknown version"),
                p.alias
            );
        }
    }
    let place = |name: &str| match &provider {
        None => name.to_string(),
        Some(p) => p.id(name),
    };
    // A vault cannot be listed from here; the plan says secrets put creates or replaces its entries.
    let names = [TOKEN_SECRET, HOOK_SECRET, HOOK_KEY].map(place);
    let existing =
        if provider.as_ref().is_none_or(SecretProvider::removable) { gateway.secret_names().await? } else { vec![] };
    let clash: Vec<&String> = names.iter().filter(|n| existing.contains(n)).collect();
    if !clash.is_empty() {
        bail!(
            "{gw}'s secret store already has {}; nucleoctl does not overwrite an entry it did not make",
            clash.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
        );
    }
    let allow = entries.join(",");
    let token_cmd =
        service.cli.handing_to(&["token", "create", "--scope", SCOPE, "--name", &id, &allow_flag, &allow], &["cat"]);
    let events = HOOK_EVENTS.join(",");
    // The hook is bound to the new token's allowlist, so it delivers only events from the chats that token may use;
    // the id is known once token create has printed it.
    let hook_cmd = |token_id: &str| {
        service.cli.command(&["hooks", "add", &id, &hook_url, "--events", &events, HOOK_ALLOWLIST_FLAG, token_id])
    };
    let test_cmd = service.cli.command(&["hooks", "test", &id, "--event", "message.new"]);
    let patch = connect_patch(&url, provider.as_ref());
    let (into, into_short) = match &provider {
        None => (format!("{gw}'s secret store"), "the secret store".to_string()),
        Some(p) => {
            let into =
                format!("{gw}'s secret provider {} through its secrets put, which creates or replaces each", p.alias);
            (into.clone(), into)
        }
    };
    let mut steps = vec![
        format!(
            "Create a Cuate token with the agent scope for {allow} and hand it on standard input straight into {into} \
             as {}, never printed: {}",
            names[0],
            shown(&token_cmd)
        ),
        format!(
            "Add the hook {id} for {events}, bound to the new token's allowlist so it delivers only events from those \
             chats, delivering to {hook_url}, and move its secret and key straight into {into_short} as {} and {} \
             ({TOKEN_ID_PLACEHOLDER} is the id token create prints): {}",
            names[1],
            names[2],
            shown(&hook_cmd(TOKEN_ID_PLACEHOLDER))
        ),
        format!("Copy {gw}'s config to {}.nucleoctl-{}.bak", gateway.config_path(), o.now),
        format!("Merge into {gw}'s config, keeping every other setting: {patch}"),
    ];
    if o.restart {
        steps.push(format!("Restart {gw} and wait for its health check"));
    }
    steps.push(format!("Send one test delivery from Cuate to {gw}: {}", shown(&test_cmd)));
    steps.push(
        "Leave the Cuate server as it runs: its version, data folder, sending switch, update settings, tokens and \
         other hooks stay as they are"
            .into(),
    );
    let note = restart_note(&config, o.restart, &gw);
    if !o.apply {
        say_plan(say, "cuate connect", "connect", &steps, &note);
        return Ok(());
    }

    let mut made = Made::default();
    let outcome =
        make_connection(remote, gateway, provider.as_ref(), &token_cmd, &hook_cmd, &patch, o, &mut made, say).await;
    let backup = match outcome {
        Ok(backup) => backup,
        Err(err) => {
            say("Taking back what this run made");
            undo(remote, gateway, &service, &made, say).await;
            return Err(err);
        }
    };
    let record = Record {
        gateway: gw.clone(),
        host: host.clone(),
        service: service.clone(),
        url,
        hook_url,
        token_id: made.token.clone().unwrap_or_default(),
        hook_id: id.clone(),
        secrets: made.secrets.clone(),
        provider: provider.clone(),
        previous_transport: previous,
        backup: backup.clone(),
        connected_at: o.now.clone(),
    };
    if let Err(err) = write_record(root, &record) {
        say("Taking back what this run made");
        let _ = gateway.patch_config(&disconnect_patch(record.previous_transport.as_deref())).await;
        undo(remote, gateway, &service, &made, say).await;
        return Err(err);
    }
    say(&format!("Merged the cuate transport into {gw}'s config; the old config is kept at {backup}"));
    if o.restart {
        say(&format!("Restarting {gw}"));
        gateway.restart().await?;
    }
    say(&note);
    say("Sending a test delivery");
    let test = remote.run(&test_cmd, None, SLOW)?;
    if test.code != 0 {
        bail!(
            "{gw} is connected, but it did not accept Cuate's test delivery: {}. {}nucleoctl cuate status shows the \
             connection, and nucleoctl cuate disconnect --apply takes it back",
            test.stderr.trim(),
            if reloads_itself(&config) || o.restart { "" } else { "It may need the restart named above. " }
        );
    }
    if let Some(line) = test.stdout.lines().rev().find(|l| l.starts_with("hook ")) {
        say(line);
    }
    say("");
    say(&format!(
        "Connected: {gw} uses the Cuate server on {host} as its iMessage transport. The server runs as it did."
    ));
    Ok(())
}

/// Hands one secret to where it is kept, and notes what it made there.
async fn keep<G: Gateway>(
    gateway: &G,
    provider: Option<&SecretProvider>,
    name: &str,
    value: &[u8],
    made: &mut Made,
) -> anyhow::Result<()> {
    match provider {
        None => {
            gateway.set_secret(name, value).await?;
            made.secrets.push(name.into());
        }
        Some(p) => {
            let id = p.id(name);
            gateway.put_secret(&p.alias, &id, value).await?;
            if p.removable() { made.secrets.push(id) } else { made.kept.push(id) }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn make_connection<G: Gateway>(
    remote: &dyn Remote,
    gateway: &G,
    provider: Option<&SecretProvider>,
    token_cmd: &[String],
    hook_cmd: &dyn Fn(&str) -> Vec<String>,
    patch: &Value,
    o: &Connect,
    made: &mut Made,
    say: &mut dyn FnMut(&str),
) -> anyhow::Result<String> {
    say("Creating the token");
    let out = checked(remote.run(token_cmd, None, QUICK)?, "token create")?;
    let (token_id, token) = match parse_handoff(&out.stdout) {
        Ok(pair) => pair,
        Err(err) => {
            // The token was made but could not be read back: it is revoked, never left unused and live.
            if let Some(id) = err.to_string().strip_prefix("handed:") {
                made.token = Some(id.to_string());
            }
            bail!("Cuate's answer to token create was not in the form nucleoctl reads");
        }
    };
    let hook_cmd = hook_cmd(&token_id);
    made.token = Some(token_id);
    keep(gateway, provider, TOKEN_SECRET, token.as_bytes(), made).await?;
    drop(token);
    match provider {
        None => say(&format!("Stored the token in {}'s secret store as {TOKEN_SECRET}", gateway.name())),
        Some(p) => say(&format!(
            "Wrote the token through {}'s secret provider {} as {}",
            gateway.name(),
            p.alias,
            p.id(TOKEN_SECRET)
        )),
    }

    say("Adding the hook");
    let out = checked(remote.run(&hook_cmd, None, QUICK)?, "hooks add")?;
    made.hook = hook_cmd.get(4).cloned();
    let (secret, key) = parse_hook(&out.stdout)?;
    keep(gateway, provider, HOOK_SECRET, secret.as_bytes(), made).await?;
    keep(gateway, provider, HOOK_KEY, key.as_bytes(), made).await?;
    drop((secret, key));
    match provider {
        None => say(&format!("Stored the hook's secret and key as {HOOK_SECRET} and {HOOK_KEY}")),
        Some(p) => say(&format!(
            "Wrote the hook's secret and key through {} as {} and {}",
            p.alias,
            p.id(HOOK_SECRET),
            p.id(HOOK_KEY)
        )),
    }

    let backup = gateway.backup_config(&o.now).await?;
    gateway.patch_config(patch).await?;
    Ok(backup)
}

async fn undo<G: Gateway>(remote: &dyn Remote, gateway: &G, service: &Service, made: &Made, say: &mut dyn FnMut(&str)) {
    if !made.secrets.is_empty() {
        match gateway.remove_secrets(&made.secrets).await {
            Ok(()) => say(&format!("  removed {} from the secret store", made.secrets.join(", "))),
            Err(err) => say(&format!("  could not remove {}: {err:#}", made.secrets.join(", "))),
        }
    }
    if !made.kept.is_empty() {
        say(&format!(
            "  left {} where the secret provider wrote them: nucleoctl cannot remove from it, and they open nothing \
             once the token is revoked and the hook removed",
            made.kept.join(", ")
        ));
    }
    if let Some(hook) = &made.hook {
        match remote.run(&service.cli.command(&["hooks", "remove", hook]), None, QUICK) {
            Ok(out) if out.code == 0 => say(&format!("  removed the hook {hook}")),
            _ => say(&format!("  could not remove the hook {hook}: run hooks remove {hook} on the Mac")),
        }
    }
    if let Some(token) = &made.token {
        match remote.run(&service.cli.command(&["token", "revoke", token]), None, QUICK) {
            Ok(out) if out.code == 0 => say(&format!("  revoked the token {token}")),
            _ => say(&format!("  could not revoke the token {token}: run token revoke {token} on the Mac")),
        }
    }
}

/// How the connection looks now, from Cuate's answers and the gateway's config. True when every part is in place.
pub async fn status<G: Gateway>(
    remote: &dyn Remote,
    gateway: &G,
    record: &Record,
    say: &mut dyn FnMut(&str),
) -> anyhow::Result<bool> {
    let seen = observe(remote, &record.service)?;
    for line in describe(&record.host, &record.service, &seen) {
        say(&line);
    }
    let tokens = remote.run(&record.service.cli.command(&["token", "list"]), None, QUICK)?;
    let token = tokens
        .stdout
        .lines()
        .find(|l| l.split_whitespace().next() == Some(record.token_id.as_str()))
        .and_then(|l| l.split_whitespace().nth(2))
        .unwrap_or("missing")
        .to_string();
    let hooks = remote.run(&record.service.cli.command(&["hooks", "list"]), None, QUICK)?;
    let hook = hooks
        .stdout
        .lines()
        .find(|l| l.split_whitespace().next() == Some(record.hook_id.as_str()))
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("missing")
        .to_string();
    let config = gateway.config().await?;
    let transport =
        config.pointer("/channels/imessage/transport").and_then(Value::as_str).unwrap_or("imsg (the default)");
    let names = if record.secrets.is_empty() { vec![] } else { gateway.secret_names().await? };
    let absent: Vec<&String> = record.secrets.iter().filter(|n| !names.contains(n)).collect();
    let vault = record.provider.as_ref().filter(|p| !p.removable());
    say(&format!("Gateway {}", record.gateway));
    say(&format!("  Transport  {transport}"));
    say(&format!("  Token      {} ({token})", record.token_id));
    say(&format!("  Hook       {} ({hook}) to {}", record.hook_id, record.hook_url));
    say(&format!(
        "  Secrets    {}",
        if let Some(p) = vault {
            format!(
                "{} through the secret provider {}, which nucleoctl cannot read back",
                [TOKEN_SECRET, HOOK_SECRET, HOOK_KEY].map(|n| p.id(n)).join(", "),
                p.alias
            )
        } else if absent.is_empty() {
            format!("{} in the secret store", record.secrets.join(", "))
        } else {
            format!("missing {}", absent.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "))
        }
    ));
    say(&format!("  Connected  {}, config backup {}", record.connected_at, record.backup));
    Ok(seen.running
        && seen.answers
        && token == "active"
        && hook == "active"
        && transport == "cuate"
        && absent.is_empty())
}

/// `cuate disconnect`'s options.
pub struct Disconnect {
    pub restart: bool,
    pub apply: bool,
    pub now: String,
}

/// Takes back exactly what `connect` made, and nothing else: the transport goes back to what it was, the secret
/// store entries go, and on the Mac the hook and the token are removed. The server keeps running as it is.
pub async fn disconnect<G: Gateway>(
    remote: &dyn Remote,
    gateway: &G,
    root: &Path,
    o: &Disconnect,
    say: &mut dyn FnMut(&str),
) -> anyhow::Result<()> {
    let gw = gateway.name().to_string();
    let record =
        read_record(root, &gw)?.ok_or_else(|| anyhow!("nucleoctl has not connected {gw} to a Cuate server"))?;
    if record.host != remote.host() {
        bail!("{gw} is connected to the Cuate server on {}, not {}", record.host, remote.host());
    }
    let config = gateway.config().await?;
    let patch = disconnect_patch(record.previous_transport.as_deref());
    let remove_hook = record.service.cli.command(&["hooks", "remove", &record.hook_id]);
    let revoke = record.service.cli.command(&["token", "revoke", &record.token_id]);
    let kept = record
        .provider
        .as_ref()
        .filter(|p| !p.removable())
        .map(|p| ([TOKEN_SECRET, HOOK_SECRET, HOOK_KEY].map(|n| p.id(n)).join(", "), p.alias.clone()));
    let mut steps = vec![
        format!("Copy {gw}'s config to {}.nucleoctl-{}.bak", gateway.config_path(), o.now),
        format!(
            "Merge into {gw}'s config, keeping every other setting: the transport goes back to {}, and the cuate \
             block goes: {patch}",
            record.previous_transport.as_deref().unwrap_or("its default, imsg")
        ),
        match &kept {
            None => format!("Remove {} from {gw}'s secret store", record.secrets.join(", ")),
            Some((ids, alias)) => format!(
                "Leave {ids} in {gw}'s secret provider {alias}: nucleoctl cannot remove from it, and they open nothing \
                 once the token is revoked and the hook removed"
            ),
        },
        format!("Remove the hook {} on {}: {}", record.hook_id, record.host, shown(&remove_hook)),
        format!("Revoke the token {} on {}: {}", record.token_id, record.host, shown(&revoke)),
    ];
    if o.restart {
        steps.push(format!("Restart {gw} and wait for its health check"));
    }
    steps.push("Leave the Cuate server running as it is, with its other tokens and hooks".into());
    let note = restart_note(&config, o.restart, &gw);
    if !o.apply {
        say_plan(say, "cuate disconnect", "disconnect", &steps, &note);
        return Ok(());
    }
    let backup = gateway.backup_config(&o.now).await?;
    gateway.patch_config(&patch).await?;
    say(&format!("Put {gw}'s transport back; the old config is kept at {backup}"));
    if !record.secrets.is_empty() {
        gateway.remove_secrets(&record.secrets).await?;
        say(&format!("Removed {} from the secret store", record.secrets.join(", ")));
    }
    if let Some((ids, alias)) = &kept {
        say(&format!("Left {ids} in the secret provider {alias}; remove them there once nothing needs them"));
    }
    let out = remote.run(&remove_hook, None, QUICK)?;
    // A hook already removed by hand is gone either way.
    if out.code != 0 && !out.stderr.contains("no hook") {
        checked(out, "hooks remove")?;
    }
    say(&format!("Removed the hook {}", record.hook_id));
    checked(remote.run(&revoke, None, QUICK)?, "token revoke")?;
    say(&format!("Revoked the token {}", record.token_id));
    remove_record(root, &gw)?;
    if o.restart {
        say(&format!("Restarting {gw}"));
        gateway.restart().await?;
    }
    say(&note);
    say(&format!("Disconnected. The Cuate server on {} runs as it did.", record.host));
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    use super::*;

    const TOKEN: &str = "cuate-agent-token-5f1e9a77";
    const SECRET: &str = "hook-secret-0c4d2b19";
    const KEY: &str = "hook-key-a8e3f640";
    const HOST: &str = "robin@mac.example";
    const ROOT: &str = "/opt/cuate/install";
    const DATA: &str = "/opt/cuate/data";

    fn help(agent: bool, bound: bool) -> String {
        // As Cuate prints it: the agent scope on a line of its own, with its allowlist option, and a hook bound to an
        // agent token's allowlist on a `hooks add` line of its own.
        let agent = if agent {
            "  token create --scope agent --name NAME --allow ENTRY [--allow ..] an agent token, held to the \
             conversations it allows\n"
        } else {
            ""
        };
        let bound = if bound {
            "  hooks add ID URL ... --allowlist-of TOKEN_ID                     an endpoint that hears only that agent \
             token's chats\n"
        } else {
            ""
        };
        format!(
            "usage: node server/src/main.js <command> [--data DIR]\n  token create --scope device|tooling|admin --name \
             NAME            print a new token, once\n{agent}  token create ... -- COMMAND [ARG...]   hand it to \
             COMMAND on stdin instead\n  hooks add ID URL [--events a,b|*] [--plaintext]                  add an \
             endpoint; prints its secret and key, once\n{bound}"
        )
    }

    /// A Mac with a Cuate server: a fake ssh runner that answers with a fake Cuate command line.
    struct FakeMac {
        agents: RefCell<Vec<Value>>,
        agent_scope: bool,
        /// `hooks add` takes `--allowlist-of` (azuretek/cuate#553).
        hook_allowlist: bool,
        events: Vec<&'static str>,
        doctor_fails: bool,
        test_accepts: bool,
        sending: bool,
        paused: bool,
        checkout: RefCell<bool>,
        tokens: RefCell<Vec<(String, String, bool)>>,
        hooks: RefCell<Vec<(String, bool)>>,
        /// Each agent token's allowlist, as Cuate read it from the `--allow` options.
        allows: RefCell<BTreeMap<String, Vec<String>>>,
        /// Each hook bound to a token's allowlist, and that token's id.
        bound: RefCell<BTreeMap<String, String>>,
        calls: RefCell<Vec<Vec<String>>>,
    }

    fn agent(main: &str) -> Value {
        json!({"Label": SERVER_LABEL, "ProgramArguments": ["/opt/homebrew/bin/node", main, "run", "--data", DATA]})
    }

    impl FakeMac {
        fn empty() -> Self {
            FakeMac {
                agents: RefCell::new(vec![]),
                agent_scope: true,
                hook_allowlist: true,
                events: vec!["message.new", "message.edited", "reaction", "chat.read"],
                doctor_fails: false,
                test_accepts: true,
                sending: true,
                paused: true,
                checkout: RefCell::new(false),
                tokens: RefCell::new(vec![("t1".into(), "device".into(), true)]),
                hooks: RefCell::new(vec![("phone".into(), true)]),
                allows: RefCell::new(BTreeMap::new()),
                bound: RefCell::new(BTreeMap::new()),
                calls: RefCell::new(vec![]),
            }
        }

        /// A server already running from an install root, with a phone's token and hook of its own.
        fn running() -> Self {
            let mac = FakeMac::empty();
            mac.agents.borrow_mut().push(agent(&format!("{ROOT}/current/server/src/main.js")));
            mac
        }

        fn calls(&self) -> Vec<Vec<String>> {
            self.calls.borrow().clone()
        }

        /// Every call that changes the Mac, the server or anything it talks to.
        fn changes(&self) -> Vec<String> {
            self.calls()
                .iter()
                .map(|argv| cuate_words(argv).join(" "))
                .filter(|w| {
                    [
                        "git",
                        "pnpm",
                        "init",
                        "service install",
                        "service restart",
                        "service update",
                        "service remove",
                        "sending",
                        "token create",
                        "token revoke",
                        "hooks add",
                        "hooks remove",
                        "hooks enable",
                        "hooks disable",
                        "hooks rotate",
                        "hooks test",
                    ]
                    .iter()
                    .any(|p| w.starts_with(p))
                })
                .collect()
        }

        fn cuate(&self, words: &[String], handoff: &[String]) -> RunOutput {
            let w: Vec<&str> = words.iter().map(String::as_str).collect();
            let ok = |stdout: String| RunOutput { code: 0, stdout, stderr: String::new() };
            let fail = |stderr: &str| RunOutput { code: 1, stdout: String::new(), stderr: stderr.into() };
            match w.as_slice() {
                ["help"] => ok(help(self.agent_scope, self.hook_allowlist)),
                ["init"] => ok("initialised\n".into()),
                ["doctor"] if self.doctor_fails => RunOutput {
                    code: 1,
                    stdout: "ok    Node 22.13.0\nfail  engine imsg cannot read the Messages database\n".into(),
                    stderr: String::new(),
                },
                ["doctor"] => ok("ok    Node 22.13.0\nok    sending is on\n".into()),
                ["service", "install", ..] => {
                    let main = if w.contains(&"--release") {
                        format!("{ROOT}/current/server/src/main.js")
                    } else {
                        "/opt/cuate/checkout/server/src/main.js".into()
                    };
                    self.agents.borrow_mut().push(agent(&main));
                    ok("done  loaded\n".into())
                }
                ["service", "status", ..] => {
                    let loaded = !self.agents.borrow().is_empty();
                    ok(format!(
                        "{}\nok    127.0.0.1:7447 answers\nok    the server started with sending {}\nok    log: x\nok    \
                         installed 0.4.2-dev.7 under {ROOT}, updates {}\nok    tailnet: https://mac.tailnet.example\n",
                        if loaded {
                            format!("ok    {SERVER_LABEL}: running, pid 4242")
                        } else {
                            format!("warn  {SERVER_LABEL}: not loaded")
                        },
                        if self.sending { "on" } else { "off" },
                        if self.paused { "paused" } else { "on" },
                    ))
                }
                ["token", "create", "--scope", scope, "--name", name, rest @ ..] => {
                    if *scope == "agent" && !self.agent_scope {
                        return fail("scope must be one of device, tooling, admin");
                    }
                    // As Cuate reads them: --allow given more than once keeps every value, each value may hold
                    // several entries separated by commas, each entry is trimmed, and an empty one refuses the token.
                    let mut entries = vec![];
                    let mut i = 0;
                    while i < rest.len() {
                        if rest[i] == "--allow" {
                            let value = rest.get(i + 1).filter(|v| !v.starts_with("--")).copied();
                            i += usize::from(value.is_some());
                            entries.extend(value.unwrap_or("").split(',').map(|e| e.trim().to_string()));
                        }
                        i += 1;
                    }
                    if *scope == "agent" && (entries.is_empty() || entries.iter().any(String::is_empty)) {
                        return fail("\"\" is not a chat id, a phone number in international form or an email address");
                    }
                    let id = format!("t{}", self.tokens.borrow().len() + 1);
                    self.tokens.borrow_mut().push((id.clone(), scope.to_string(), true));
                    let allowed = format!("; allowed: {}", entries.join(", "));
                    self.allows.borrow_mut().insert(id.clone(), entries);
                    assert_eq!(handoff, ["cat"], "the token is always handed off");
                    ok(format!("{TOKEN}\ntoken {id} ({scope}) for {name}{allowed} was handed to cat and not printed\n"))
                }
                ["token", "list"] => ok(self
                    .tokens
                    .borrow()
                    .iter()
                    .map(|(id, scope, on)| {
                        format!("{id}  {scope}  {}  n  created x\n", if *on { "active" } else { "revoked" })
                    })
                    .collect()),
                ["token", "revoke", id] => {
                    for t in self.tokens.borrow_mut().iter_mut().filter(|t| t.0 == *id) {
                        t.2 = false;
                    }
                    ok(format!("revoked {id}\n"))
                }
                ["hooks", "list"] => ok(self
                    .hooks
                    .borrow()
                    .iter()
                    .map(|(id, on)| format!("{id}  {}  https://x  events *\n", if *on { "active" } else { "disabled" }))
                    .collect()),
                ["hooks", "add", id, url, "--events", events, rest @ ..] => {
                    assert!(url.starts_with("https://"));
                    assert_eq!(*events, "message.new,message.edited,reaction");
                    let of = match rest {
                        [] => None,
                        ["--allowlist-of", token] => Some(token.to_string()),
                        other => panic!("the fake Cuate does not know hooks add ... {other:?}"),
                    };
                    let mut bound = String::new();
                    // A Cuate without --allowlist-of ignores an option it does not know, and the hook it adds hears
                    // every chat, which is why nucleoctl reads the server's help before it adds one.
                    if let (Some(token), true) = (of, self.hook_allowlist) {
                        let agent = self.tokens.borrow().iter().any(|t| t.0 == token && t.1 == "agent" && t.2);
                        if !agent {
                            return fail(&format!(
                                "--allowlist-of {token} is not an active agent token: token list names them"
                            ));
                        }
                        bound = format!(", only for the conversations on the allowlist of token {token}");
                        self.bound.borrow_mut().insert(id.to_string(), token);
                    }
                    self.hooks.borrow_mut().push((id.to_string(), true));
                    ok(format!(
                        "hook {id} added for {events}{bound}. These are shown once; store them with the receiver \
                         now:\nsecret {SECRET}\nkey    k1 {KEY}\nthe running service reloaded its hooks: 2 of 2 active\n"
                    ))
                }
                ["hooks", "remove", id] => {
                    self.hooks.borrow_mut().retain(|h| h.0 != *id);
                    ok(format!("hook {id} removed\n"))
                }
                ["hooks", "test", id, ..] if self.test_accepts => ok(format!(
                    "sending hook.test to hook {id}\nhook {id} accepted the test delivery: status 200 after 1 attempt\n"
                )),
                ["hooks", "test", id, ..] => fail(&format!("hook {id} did not accept the test delivery: status 404")),
                other => panic!("the fake Cuate does not know {other:?}"),
            }
        }
    }

    /// The Cuate words of a call, without the Node, main.js, --data, --install-root and the hand-off; a call that
    /// is not Cuate's keeps its program name first.
    fn cuate_words(argv: &[String]) -> Vec<String> {
        if argv.len() > 1 && argv[1].ends_with("server/src/main.js") {
            let mut words = vec![];
            let mut i = 2;
            while i < argv.len() && argv[i] != "--" {
                if argv[i] == "--data" || argv[i] == "--install-root" {
                    i += 2;
                    continue;
                }
                words.push(argv[i].clone());
                i += 1;
            }
            words
        } else {
            argv.to_vec()
        }
    }

    impl Remote for FakeMac {
        fn host(&self) -> &str {
            HOST
        }

        fn run(&self, argv: &[String], input: Option<&[u8]>, _: Duration) -> anyhow::Result<RunOutput> {
            assert!(input.is_none(), "nothing goes to the Mac on standard input");
            self.calls.borrow_mut().push(argv.to_vec());
            let ok = |stdout: String| Ok(RunOutput { code: 0, stdout, stderr: String::new() });
            match argv[0].as_str() {
                "/bin/sh" if argv[2].contains("LaunchAgents") => {
                    ok(self.agents.borrow().iter().map(|a| format!("{a}\n")).collect())
                }
                "test" => Ok(RunOutput { code: if *self.checkout.borrow() { 0 } else { 1 }, ..Default::default() }),
                "git" => {
                    *self.checkout.borrow_mut() = true;
                    ok(String::new())
                }
                "pnpm" => ok(String::new()),
                "curl" => ok(r#"{"ok":true,"version":"0.4.2-dev.7","commit":"abc1234"}"#.into()),
                _ if argv.get(1).map(String::as_str) == Some("-e") => ok(self.events.join(",")),
                _ if argv.len() > 1 && argv[1].ends_with("server/src/main.js") => {
                    let cut = argv.iter().position(|a| a == "--").unwrap_or(argv.len());
                    let handoff = argv.get(cut + 1..).unwrap_or(&[]).to_vec();
                    Ok(self.cuate(&cuate_words(argv), &handoff))
                }
                other => panic!("the fake Mac does not run {other}"),
            }
        }
    }

    /// A gateway whose config merges patches the way the gateway's own `config patch` does.
    struct FakeGateway {
        config: RefCell<Value>,
        backups: RefCell<Vec<(String, Value)>>,
        secrets: RefCell<BTreeMap<String, Vec<u8>>>,
        fail_secret: Option<&'static str>,
        /// What `secrets put` was handed: the provider, the id and the value.
        puts: RefCell<Vec<(String, String, Vec<u8>)>>,
        can_put: bool,
        /// The release its image's version label names.
        release: Option<&'static str>,
        fail_put: Option<&'static str>,
        restarts: RefCell<u32>,
        patches: RefCell<Vec<Value>>,
    }

    fn merge(target: &mut Value, patch: &Value) {
        let Some(p) = patch.as_object() else {
            *target = patch.clone();
            return;
        };
        if !target.is_object() {
            *target = json!({});
        }
        let t = target.as_object_mut().unwrap();
        for (k, v) in p {
            if v.is_null() {
                t.remove(k);
            } else {
                merge(t.entry(k.clone()).or_insert(Value::Null), v);
            }
        }
    }

    impl FakeGateway {
        fn with(config: Value) -> Self {
            FakeGateway {
                config: RefCell::new(config),
                backups: RefCell::new(vec![]),
                secrets: RefCell::new(BTreeMap::new()),
                fail_secret: None,
                puts: RefCell::new(vec![]),
                can_put: true,
                release: None,
                fail_put: None,
                restarts: RefCell::new(0),
                patches: RefCell::new(vec![]),
            }
        }
    }

    impl Gateway for FakeGateway {
        fn name(&self) -> &str {
            "nucleo-gateway"
        }
        fn config_path(&self) -> &str {
            "/state/.openclaw/openclaw.json"
        }
        async fn config(&self) -> anyhow::Result<Value> {
            Ok(self.config.borrow().clone())
        }
        async fn backup_config(&self, stamp: &str) -> anyhow::Result<String> {
            let path = format!("{}.nucleoctl-{stamp}.bak", self.config_path());
            self.backups.borrow_mut().push((path.clone(), self.config.borrow().clone()));
            Ok(path)
        }
        async fn patch_config(&self, patch: &Value) -> anyhow::Result<()> {
            self.patches.borrow_mut().push(patch.clone());
            merge(&mut self.config.borrow_mut(), patch);
            Ok(())
        }
        async fn secret_names(&self) -> anyhow::Result<Vec<String>> {
            Ok(self.secrets.borrow().keys().cloned().collect())
        }
        async fn set_secret(&self, name: &str, value: &[u8]) -> anyhow::Result<()> {
            if self.fail_secret == Some(name) {
                bail!("the store refused {name}");
            }
            self.secrets.borrow_mut().insert(name.into(), value.to_vec());
            Ok(())
        }
        async fn remove_secrets(&self, names: &[String]) -> anyhow::Result<()> {
            for n in names {
                self.secrets.borrow_mut().remove(n);
            }
            Ok(())
        }
        async fn can_put_secret(&self) -> anyhow::Result<bool> {
            Ok(self.can_put)
        }
        async fn release(&self) -> anyhow::Result<Option<String>> {
            Ok(self.release.map(str::to_string))
        }
        async fn put_secret(&self, provider: &str, id: &str, value: &[u8]) -> anyhow::Result<()> {
            if self.fail_put.is_some_and(|name| id.ends_with(name)) {
                bail!("the provider refused {id}");
            }
            self.puts.borrow_mut().push((provider.into(), id.into(), value.to_vec()));
            Ok(())
        }
        async fn restart(&self) -> anyhow::Result<()> {
            *self.restarts.borrow_mut() += 1;
            Ok(())
        }
    }

    fn original() -> Value {
        json!({
            "gateway": {"mode": "local", "auth": {"mode": "token", "token": "gateway-sign-in"}},
            "channels": {"imessage": {"enabled": true, "allowFrom": ["+15550100"]}, "telegram": {"enabled": true}},
            "agents": {"defaults": {"model": "example/model"}},
        })
    }

    fn state_dir() -> PathBuf {
        let mut random = [0u8; 6];
        getrandom::fill(&mut random).unwrap();
        let dir = std::env::temp_dir()
            .join(format!("nucleoctl-cuate-test-{}", random.iter().map(|b| format!("{b:02x}")).collect::<String>()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn options(apply: bool) -> Connect {
        Connect {
            gateway_url: "https://gateway.example.ts.net/".into(),
            url: None,
            allow: vec!["chat-family".into(), "chat-robin".into()],
            data: None,
            install_root: None,
            restart: false,
            apply,
            now: "20261229T183000Z".into(),
            secret_provider: None,
        }
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(future)
    }

    /// Runs connect and returns its output lines, joined.
    fn connect_with(mac: &FakeMac, gw: &FakeGateway, root: &Path, o: &Connect) -> (anyhow::Result<()>, String) {
        let mut out = vec![];
        let r = block_on(connect(mac, gw, root, o, &mut |l| out.push(l.to_string())));
        (r, out.join("\n"))
    }

    fn disconnect_with(mac: &FakeMac, gw: &FakeGateway, root: &Path, apply: bool) -> (anyhow::Result<()>, String) {
        let mut out = vec![];
        let o = Disconnect { restart: false, apply, now: "20261230T090000Z".into() };
        let r = block_on(disconnect(mac, gw, root, &o, &mut |l| out.push(l.to_string())));
        (r, out.join("\n"))
    }

    #[test]
    fn a_dry_run_prints_the_plan_and_changes_nothing() {
        let mac = FakeMac::running();
        let gw = FakeGateway::with(original());
        let root = state_dir();
        let (r, out) = connect_with(&mac, &gw, &root, &options(false));
        r.unwrap();
        assert!(out.contains("nucleoctl cuate connect will:"), "{out}");
        assert!(
            out.contains("token create --scope agent --name nucleo-nucleo-gateway --allow chat-family,chat-robin"),
            "{out}"
        );
        assert!(
            out.contains(
                "hooks add nucleo-nucleo-gateway https://gateway.example.ts.net/webhooks/imessage/cuate --events \
                 message.new,message.edited,reaction --allowlist-of TOKEN_ID"
            ),
            "{out}"
        );
        assert!(out.contains("bound to the new token's allowlist"), "{out}");
        assert!(out.contains("Nothing has changed. Run it again with --apply to connect."), "{out}");
        assert!(mac.changes().is_empty(), "{:?}", mac.changes());
        assert_eq!(*gw.config.borrow(), original());
        assert!(gw.backups.borrow().is_empty() && gw.secrets.borrow().is_empty() && gw.patches.borrow().is_empty());
        assert!(read_record(&root, "nucleo-gateway").unwrap().is_none());

        let empty = FakeMac::empty();
        let mut out = vec![];
        let o = Install {
            release: true,
            version: None,
            data: None,
            install_root: None,
            checkout: DEFAULT_CHECKOUT.into(),
            tailscale: true,
            apply: false,
        };
        install(&empty, &o, &mut |l| out.push(l.to_string())).unwrap();
        let out = out.join("\n");
        assert!(out.contains("git clone --depth 1 https://github.com/azuretek/cuate ~/cuate"), "{out}");
        assert!(out.contains("node ~/cuate/server/src/main.js service install --release --tailscale"), "{out}");
        assert!(out.contains("Nothing has changed"), "{out}");
        assert!(empty.changes().is_empty(), "{:?}", empty.changes());
    }

    #[test]
    fn install_runs_cuates_own_commands_in_order_and_reports_the_service() {
        let mac = FakeMac::empty();
        let mut out = vec![];
        let o = Install {
            release: false,
            version: Some("0.4.2-dev.7".into()),
            data: Some("~/cuate-data".into()),
            install_root: None,
            checkout: "~/src/cuate".into(),
            tailscale: true,
            apply: true,
        };
        install(&mac, &o, &mut |l| out.push(l.to_string())).unwrap();
        let changes = mac.changes();
        assert!(changes[0].starts_with("git clone"), "{changes:?}");
        assert!(changes[1].starts_with("pnpm --dir ~/src/cuate install"), "{changes:?}");
        assert_eq!(changes[2..], ["init", "service install --release --version 0.4.2-dev.7 --tailscale"]);
        let calls = mac.calls();
        let doctor = calls.iter().position(|c| cuate_words(c) == ["doctor"]).unwrap();
        let service =
            calls.iter().position(|c| cuate_words(c).starts_with(&["service".into(), "install".into()])).unwrap();
        assert!(doctor < service, "doctor runs before service install");
        assert!(calls[service].windows(2).any(|w| w == ["--data", "~/cuate-data"]));
        assert!(cuate_words(calls.last().unwrap()).starts_with(&["service".into(), "status".into()]));
        assert!(out.join("\n").contains("running, pid 4242"));
    }

    #[test]
    fn a_doctor_failure_stops_install_before_the_service_is_installed() {
        let mac = FakeMac { doctor_fails: true, ..FakeMac::empty() };
        *mac.checkout.borrow_mut() = true;
        let o = Install {
            release: true,
            version: None,
            data: None,
            install_root: None,
            checkout: DEFAULT_CHECKOUT.into(),
            tailscale: false,
            apply: true,
        };
        let err = install(&mac, &o, &mut |_| {}).unwrap_err().to_string();
        assert!(err.contains("engine imsg cannot read the Messages database"), "{err}");
        assert!(err.contains("not installed"), "{err}");
        assert!(!mac.changes().iter().any(|c| c.starts_with("service install")), "{:?}", mac.changes());
        assert!(mac.agents.borrow().is_empty());
    }

    #[test]
    fn install_refuses_over_a_server_that_already_runs_and_points_to_adopt() {
        let mac = FakeMac::running();
        let o = Install {
            release: true,
            version: None,
            data: None,
            install_root: None,
            checkout: DEFAULT_CHECKOUT.into(),
            tailscale: true,
            apply: true,
        };
        let err = install(&mac, &o, &mut |_| {}).unwrap_err().to_string();
        assert!(err.contains("already runs") && err.contains("nucleoctl cuate adopt --host"), "{err}");
        assert!(mac.changes().is_empty(), "{:?}", mac.changes());
        assert_eq!(mac.agents.borrow().len(), 1);
    }

    #[test]
    fn secrets_never_appear_in_output_logs_arguments_or_the_record() {
        let mac = FakeMac::running();
        let gw = FakeGateway::with(original());
        let root = state_dir();
        let (r, out) = connect_with(&mac, &gw, &root, &options(true));
        r.unwrap();
        let record = std::fs::read_to_string(root.join("cuate/nucleo-gateway.json")).unwrap();
        let argv = format!("{:?}", mac.calls());
        let patches = format!("{:?}", gw.patches.borrow());
        for secret in [TOKEN, SECRET, KEY] {
            assert!(!out.contains(secret), "{secret} in the output: {out}");
            assert!(!argv.contains(secret), "{secret} in an argument: {argv}");
            assert!(!record.contains(secret), "{secret} in the record: {record}");
            assert!(!patches.contains(secret), "{secret} in the config: {patches}");
        }
        // They are in the secret store, and nowhere else.
        let store = gw.secrets.borrow();
        assert_eq!(store[TOKEN_SECRET], TOKEN.as_bytes());
        assert_eq!(store[HOOK_SECRET], SECRET.as_bytes());
        // The key as Cuate prints it after "key", kid first, as the gateway's receiver reads it.
        assert_eq!(store[HOOK_KEY], format!("k1 {KEY}").as_bytes());
        // A failure says what failed without repeating Cuate's answer.
        assert!(!parse_hook("secret only-this").unwrap_err().to_string().contains("only-this"));
        assert!(!parse_handoff("first-held-line\nsecond-held-line\n").unwrap_err().to_string().contains("held-line"));
    }

    #[test]
    fn the_config_merge_keeps_every_other_setting_and_a_dated_backup() {
        let mac = FakeMac::running();
        let gw = FakeGateway::with(original());
        let root = state_dir();
        let (r, out) = connect_with(&mac, &gw, &root, &options(true));
        r.unwrap();
        let config = gw.config.borrow().clone();
        assert_eq!(config["gateway"], original()["gateway"]);
        assert_eq!(config["agents"], original()["agents"]);
        assert_eq!(config["channels"]["telegram"], original()["channels"]["telegram"]);
        assert_eq!(config["channels"]["imessage"]["allowFrom"], json!(["+15550100"]));
        assert_eq!(config["channels"]["imessage"]["transport"], "cuate");
        let block = &config["channels"]["imessage"]["cuate"];
        assert_eq!(block["url"], "https://mac.tailnet.example");
        assert_eq!(block["tokenRef"], json!({"source": "store", "provider": "default", "id": "CUATE_TOKEN"}));
        assert_eq!(block["hook"]["secretRef"]["id"], "CUATE_HOOK_SECRET");
        assert_eq!(block["hook"]["keyRef"]["id"], "CUATE_HOOK_KEY");
        assert_eq!(block["catchUp"], true);
        let backups = gw.backups.borrow();
        assert_eq!(backups.len(), 1);
        assert_eq!(backups[0].0, "/state/.openclaw/openclaw.json.nucleoctl-20261229T183000Z.bak");
        assert_eq!(backups[0].1, original());
        assert!(out.contains("No restart is needed"), "{out}");
        assert_eq!(*gw.restarts.borrow(), 0);
        let record = read_record(&root, "nucleo-gateway").unwrap().unwrap();
        assert_eq!(record.backup, backups[0].0);
        assert_eq!(record.previous_transport, None);
    }

    #[test]
    fn adopt_reads_the_running_server_and_leaves_it_as_it_is() {
        let mac = FakeMac::running();
        let gw = FakeGateway::with(original());
        let (r, out) = connect_with(&mac, &gw, &state_dir(), &options(true));
        r.unwrap();
        for said in [
            "Version    0.4.2-dev.7 (abc1234)",
            "Sending    on",
            "installed release 0.4.2-dev.7, automatic updates paused",
            "Tailnet    https://mac.tailnet.example",
            "Doctor     passed",
            &format!("Data       {DATA}"),
        ] {
            assert!(out.contains(said), "{said} not in {out}");
        }
        // Only the token and the hook Núcleo needs are made, and the test delivery sent; the server is not touched.
        assert_eq!(
            mac.changes(),
            [
                "token create --scope agent --name nucleo-nucleo-gateway --allow chat-family,chat-robin",
                "hooks add nucleo-nucleo-gateway https://gateway.example.ts.net/webhooks/imessage/cuate --events \
                 message.new,message.edited,reaction --allowlist-of t2",
                "hooks test nucleo-nucleo-gateway --event message.new",
            ]
        );
        // The hook hears only the chats on the allowlist of the token this run made.
        assert_eq!(mac.bound.borrow().get("nucleo-nucleo-gateway").map(String::as_str), Some("t2"));
        assert!(mac.tokens.borrow().contains(&("t2".into(), "agent".into(), true)));
        assert!(mac.tokens.borrow().contains(&("t1".into(), "device".into(), true)));
        assert!(mac.hooks.borrow().contains(&("phone".into(), true)));
        // Every Cuate command ran on the server's own data folder, with the Node its LaunchAgent names.
        for call in mac.calls().iter().filter(|c| c.len() > 1 && c[1].ends_with("main.js")) {
            assert_eq!(call[0], "/opt/homebrew/bin/node");
            assert!(call.windows(2).any(|w| w == ["--data", DATA]), "{call:?}");
        }
    }

    #[test]
    fn refuses_a_server_without_the_agent_scope_and_names_the_update_without_running_it() {
        let mac = FakeMac { agent_scope: false, ..FakeMac::running() };
        let gw = FakeGateway::with(original());
        let root = state_dir();
        let (r, _) = connect_with(&mac, &gw, &root, &options(true));
        let err = r.unwrap_err().to_string();
        assert!(err.contains("has no agent token scope"), "{err}");
        assert!(err.contains("nothing was changed"), "{err}");
        assert!(err.contains("service update --release"), "{err}");
        assert!(err.contains("device scope is not used instead"), "{err}");
        assert!(mac.changes().is_empty(), "{:?}", mac.changes());
        assert!(!mac.calls().iter().any(|c| cuate_words(c).starts_with(&["service".into(), "update".into()])));
        assert_eq!(*gw.config.borrow(), original());
        assert!(gw.secrets.borrow().is_empty());
        assert!(read_record(&root, "nucleo-gateway").unwrap().is_none());

        let mac = FakeMac { events: vec!["message.new"], ..FakeMac::running() };
        let (r, _) = connect_with(&mac, &gw, &root, &options(true));
        let err = r.unwrap_err().to_string();
        assert!(err.contains("does not send the hook events message.edited, reaction"), "{err}");
        assert!(mac.changes().is_empty());
    }

    #[test]
    fn refuses_a_server_whose_hooks_cannot_be_bound_to_the_allowlist() {
        // Cuate before azuretek/cuate#553 ignores --allowlist-of and would add a hook that hears every chat.
        let mac = FakeMac { hook_allowlist: false, ..FakeMac::running() };
        let gw = FakeGateway::with(original());
        let root = state_dir();
        for apply in [false, true] {
            let (r, out) = connect_with(&mac, &gw, &root, &options(apply));
            let err = r.unwrap_err().to_string();
            assert!(err.contains("cannot bind a hook to a token's allowlist (hooks add --allowlist-of)"), "{err}");
            assert!(err.contains("azuretek/cuate#553"), "{err}");
            assert!(err.contains("nothing was changed"), "{err}");
            assert!(err.contains("service update --release"), "{err}");
            assert!(!out.contains("will:"), "no plan for a server that cannot do it: {out}");
        }
        assert!(mac.changes().is_empty(), "{:?}", mac.changes());
        assert_eq!(*gw.config.borrow(), original());
        assert!(gw.secrets.borrow().is_empty() && gw.backups.borrow().is_empty());
        assert!(read_record(&root, "nucleo-gateway").unwrap().is_none());
    }

    #[test]
    fn each_allow_entry_reaches_the_token_as_given() {
        let mac = FakeMac::running();
        let gw = FakeGateway::with(original());
        let entries = ["+1 555 555 0100", "chat:42", "jordan@example.com"];
        let o = Connect { allow: entries.iter().map(|e| e.to_string()).collect(), ..options(true) };
        let (r, _) = connect_with(&mac, &gw, &state_dir(), &o);
        r.unwrap();
        assert_eq!(mac.allows.borrow().get("t2").cloned(), Some(strings(&entries)));

        // An empty entry, from --allow a,,b or --allow '', is refused before the Mac is asked anything.
        let mac = FakeMac::running();
        let gw = FakeGateway::with(original());
        for allow in [vec!["chat-family", ""], vec![" "]] {
            let o = Connect { allow: strings(&allow), ..options(true) };
            let (r, _) = connect_with(&mac, &gw, &state_dir(), &o);
            let err = r.unwrap_err().to_string();
            assert!(err.contains("an empty --allow entry"), "{err}");
        }
        assert!(mac.calls().is_empty(), "{:?}", mac.calls());
        assert!(gw.secrets.borrow().is_empty());
    }

    #[test]
    fn disconnect_reverses_connect_and_leaves_the_server_running() {
        let mac = FakeMac::running();
        let gw = FakeGateway::with(original());
        let root = state_dir();
        connect_with(&mac, &gw, &root, &options(true)).0.unwrap();
        let before = mac.calls().len();

        let (r, out) = disconnect_with(&mac, &gw, &root, false);
        r.unwrap();
        assert!(out.contains("Nothing has changed"), "{out}");
        assert_eq!(mac.calls().len(), before, "a dry run asks the Mac nothing");
        assert_eq!(gw.secrets.borrow().len(), 3);

        let (r, out) = disconnect_with(&mac, &gw, &root, true);
        r.unwrap();
        assert_eq!(*gw.config.borrow(), original(), "the config is as it was before connect");
        assert!(gw.secrets.borrow().is_empty());
        assert_eq!(gw.backups.borrow().len(), 2, "disconnect keeps a backup too");
        assert!(read_record(&root, "nucleo-gateway").unwrap().is_none());
        let later: Vec<String> = mac.calls()[before..].iter().map(|c| cuate_words(c).join(" ")).collect();
        assert_eq!(later, ["hooks remove nucleo-nucleo-gateway", "token revoke t2"]);
        assert!(mac.tokens.borrow().contains(&("t2".into(), "agent".into(), false)));
        assert!(mac.tokens.borrow().contains(&("t1".into(), "device".into(), true)));
        assert_eq!(*mac.hooks.borrow(), [("phone".to_string(), true)]);
        assert_eq!(mac.agents.borrow().len(), 1, "the server's LaunchAgent stays");
        assert!(out.contains("runs as it did"), "{out}");

        // A transport set before connect comes back.
        let mut with_imsg = original();
        with_imsg["channels"]["imessage"]["transport"] = json!("imsg");
        let gw = FakeGateway::with(with_imsg.clone());
        connect_with(&mac, &gw, &root, &options(true)).0.unwrap();
        disconnect_with(&mac, &gw, &root, true).0.unwrap();
        assert_eq!(*gw.config.borrow(), with_imsg);
    }

    #[test]
    fn a_failure_partway_takes_back_the_token_hook_and_secrets_it_made() {
        let mac = FakeMac::running();
        let gw = FakeGateway { fail_secret: Some(HOOK_KEY), ..FakeGateway::with(original()) };
        let root = state_dir();
        let (r, _) = connect_with(&mac, &gw, &root, &options(true));
        assert!(r.unwrap_err().to_string().contains("refused CUATE_HOOK_KEY"));
        assert!(gw.secrets.borrow().is_empty());
        assert_eq!(*gw.config.borrow(), original());
        assert!(mac.tokens.borrow().contains(&("t2".into(), "agent".into(), false)), "the token is revoked");
        assert_eq!(*mac.hooks.borrow(), [("phone".to_string(), true)]);
        assert!(read_record(&root, "nucleo-gateway").unwrap().is_none());
    }

    #[test]
    fn refuses_a_gateway_address_off_the_tailnet_and_says_why() {
        for url in [
            "https://gateway.example.com",
            "https://203.0.113.5",
            "https://100.128.0.1",
            "https://[2001:db8::1]",
            "http://gateway.example.ts.net",
            "https://gateway.example.ts.net/base",
        ] {
            let mac = FakeMac::running();
            let gw = FakeGateway::with(original());
            let o = Connect { gateway_url: url.into(), ..options(true) };
            let (r, _) = connect_with(&mac, &gw, &state_dir(), &o);
            let err = r.unwrap_err().to_string();
            assert!(err.contains("accepts deliveries only from tailnet or loopback addresses"), "{url}: {err}");
            assert!(mac.changes().is_empty(), "{url}: {:?}", mac.changes());
            assert!(gw.secrets.borrow().is_empty() && gw.patches.borrow().is_empty());
        }
        for (url, hook) in [
            ("https://gateway.example.ts.net", "https://gateway.example.ts.net/webhooks/imessage/cuate"),
            ("https://Gateway.Example.TS.NET/", "https://Gateway.Example.TS.NET/webhooks/imessage/cuate"),
            ("https://100.101.102.103:8443", "https://100.101.102.103:8443/webhooks/imessage/cuate"),
            ("https://[fd7a:115c:a1e0::1]", "https://[fd7a:115c:a1e0::1]/webhooks/imessage/cuate"),
            ("http://127.0.0.1:18789", "http://127.0.0.1:18789/webhooks/imessage/cuate"),
            ("http://localhost:18789/", "http://localhost:18789/webhooks/imessage/cuate"),
        ] {
            assert_eq!(hook_url(url).unwrap(), hook, "{url}");
        }
    }

    #[test]
    fn says_whether_a_restart_is_needed_and_restarts_only_when_asked() {
        let mac = FakeMac::running();
        let mut off = original();
        off["gateway"]["reload"] = json!({"mode": "off"});
        let gw = FakeGateway::with(off);
        let root = state_dir();
        let (r, out) = connect_with(&mac, &gw, &root, &options(true));
        r.unwrap();
        assert!(out.contains("A restart is needed"), "{out}");
        assert_eq!(*gw.restarts.borrow(), 0);
        disconnect_with(&mac, &gw, &root, true).0.unwrap();

        let o = Connect { restart: true, ..options(true) };
        let (r, out) = connect_with(&mac, &gw, &root, &o);
        r.unwrap();
        assert!(out.contains("restarted, because --restart was passed"), "{out}");
        assert_eq!(*gw.restarts.borrow(), 1);
    }

    #[test]
    fn status_reads_both_sides_of_the_connection() {
        let mac = FakeMac::running();
        let gw = FakeGateway::with(original());
        let root = state_dir();
        connect_with(&mac, &gw, &root, &options(true)).0.unwrap();
        let record = read_record(&root, "nucleo-gateway").unwrap().unwrap();
        let mut out = vec![];
        assert!(block_on(status(&mac, &gw, &record, &mut |l| out.push(l.to_string()))).unwrap());
        let out = out.join("\n");
        assert!(out.contains("Transport  cuate") && out.contains("Token      t2 (active)"), "{out}");
        mac.cuate(&["token".into(), "revoke".into(), "t2".into()], &[]);
        assert!(!block_on(status(&mac, &gw, &record, &mut |_| {})).unwrap());
    }

    fn with_vault() -> Value {
        let mut config = original();
        config["secrets"] = json!({"providers": {"onepassword": {
            "source": "exec",
            "pluginIntegration": {"pluginId": "onepassword", "integrationId": "onepassword"},
        }}});
        config
    }

    fn through(alias: &str, prefix: &str, apply: bool) -> Connect {
        Connect {
            secret_provider: Some(SecretChoice { alias: alias.into(), id_prefix: prefix.into() }),
            ..options(apply)
        }
    }

    fn vault_ref(name: &str) -> Value {
        json!({"source": "exec", "provider": "onepassword", "id": format!("Automation/Cuate/{name}")})
    }

    #[test]
    fn a_secret_provider_gets_each_secret_through_secrets_put_and_the_refs_name_it() {
        let mac = FakeMac::running();
        let gw = FakeGateway::with(with_vault());
        let root = state_dir();
        let (r, out) = connect_with(&mac, &gw, &root, &through("onepassword", "Automation/Cuate/", true));
        r.unwrap();
        assert_eq!(
            *gw.puts.borrow(),
            [
                ("onepassword".to_string(), "Automation/Cuate/CUATE_TOKEN".to_string(), TOKEN.as_bytes().to_vec()),
                ("onepassword".into(), "Automation/Cuate/CUATE_HOOK_SECRET".into(), SECRET.as_bytes().to_vec()),
                ("onepassword".into(), "Automation/Cuate/CUATE_HOOK_KEY".into(), format!("k1 {KEY}").into_bytes()),
            ]
        );
        assert!(gw.secrets.borrow().is_empty(), "the secret store is not touched");
        let block = gw.config.borrow()["channels"]["imessage"]["cuate"].clone();
        assert_eq!(block["tokenRef"], vault_ref(TOKEN_SECRET));
        assert_eq!(block["hook"]["secretRef"], vault_ref(HOOK_SECRET));
        assert_eq!(block["hook"]["keyRef"], vault_ref(HOOK_KEY));
        let saved = std::fs::read_to_string(root.join("cuate/nucleo-gateway.json")).unwrap();
        let argv = format!("{:?}", mac.calls());
        let patches = format!("{:?}", gw.patches.borrow());
        for secret in [TOKEN, SECRET, KEY] {
            assert!(!out.contains(secret), "{secret} in the output: {out}");
            assert!(!argv.contains(secret), "{secret} in an argument: {argv}");
            assert!(!saved.contains(secret), "{secret} in the record: {saved}");
            assert!(!patches.contains(secret), "{secret} in the config: {patches}");
        }
        let record = read_record(&root, "nucleo-gateway").unwrap().unwrap();
        assert_eq!(record.provider.map(|p| (p.alias, p.source)), Some(("onepassword".into(), "exec".into())));
        assert!(record.secrets.is_empty(), "nothing in the store to take back");
    }

    #[test]
    fn without_a_secret_provider_the_refs_stay_in_the_store_and_secrets_put_is_never_used() {
        let mac = FakeMac::running();
        let gw = FakeGateway { can_put: false, ..FakeGateway::with(original()) };
        connect_with(&mac, &gw, &state_dir(), &options(true)).0.unwrap();
        assert!(gw.puts.borrow().is_empty());
        assert_eq!(gw.secrets.borrow().len(), 3);
        assert_eq!(
            gw.config.borrow()["channels"]["imessage"]["cuate"]["tokenRef"],
            json!({"source": "store", "provider": "default", "id": "CUATE_TOKEN"})
        );
    }

    #[test]
    fn a_store_provider_alias_is_written_through_secrets_put_and_kept_for_disconnect() {
        let mut config = original();
        config["secrets"] = json!({"providers": {"team": {"source": "store"}}});
        let mac = FakeMac::running();
        let gw = FakeGateway::with(config);
        let root = state_dir();
        connect_with(&mac, &gw, &root, &through("team", "", true)).0.unwrap();
        assert_eq!(
            gw.puts.borrow().iter().map(|p| p.1.as_str()).collect::<Vec<_>>(),
            [TOKEN_SECRET, HOOK_SECRET, HOOK_KEY]
        );
        assert_eq!(
            gw.config.borrow()["channels"]["imessage"]["cuate"]["tokenRef"],
            json!({"source": "store", "provider": "team", "id": "CUATE_TOKEN"})
        );
        let record = read_record(&root, "nucleo-gateway").unwrap().unwrap();
        assert_eq!(record.secrets, [TOKEN_SECRET, HOOK_SECRET, HOOK_KEY]);
    }

    #[test]
    fn refuses_a_secret_provider_on_a_gateway_without_secrets_put_and_names_the_release() {
        let mac = FakeMac::running();
        let gw = FakeGateway { can_put: false, ..FakeGateway::with(with_vault()) };
        let (r, _) = connect_with(&mac, &gw, &state_dir(), &through("onepassword", "Automation/Cuate/", true));
        let err = r.unwrap_err().to_string();
        assert!(err.contains("secrets put") && err.contains(SECRETS_PUT_NUCLEO), "{err}");
        assert!(!mac.calls().iter().any(|c| c.iter().any(|w| w == "create" || w == "add")), "nothing was made");
        assert!(gw.puts.borrow().is_empty());
        assert_eq!(*gw.config.borrow(), with_vault());
    }

    #[test]
    fn refuses_a_secret_provider_the_gateway_reads_but_cannot_write() {
        for (provider, said) in [
            (json!({"source": "env"}), "env provider"),
            (json!({"source": "file", "path": "/run/secrets.json"}), "file provider"),
            (json!({"source": "exec", "command": "/usr/local/bin/resolve"}), "secrets.providers.vars.write"),
            (
                json!({"source": "exec", "command": "/usr/local/bin/resolve", "write": {"args": ["--write"]}}),
                "secrets.providers.vars.write",
            ),
        ] {
            let mut config = original();
            config["secrets"] = json!({"providers": {"vars": provider}});
            let mac = FakeMac::running();
            let gw = FakeGateway::with(config);
            let (r, _) = connect_with(&mac, &gw, &state_dir(), &through("vars", "", true));
            let err = r.unwrap_err().to_string();
            assert!(err.contains(said), "{err}");
            assert!(gw.puts.borrow().is_empty() && gw.secrets.borrow().is_empty());
            assert!(!mac.calls().iter().any(|c| c.iter().any(|w| w == "create")), "no token was made");
        }
        let (r, _) = connect_with(
            &FakeMac::running(),
            &FakeGateway::with(original()),
            &state_dir(),
            &through("nowhere", "", true),
        );
        assert!(r.unwrap_err().to_string().contains("no secret provider nowhere"));
    }

    fn with_own_writer() -> Value {
        let mut config = original();
        config["secrets"] = json!({"providers": {"vault": {
            "source": "exec",
            "command": "/opt/resolver/bin/resolve",
            "args": ["--read"],
            "write": {"command": "/opt/resolver/bin/resolve", "args": ["--write"]},
        }}});
        config
    }

    #[test]
    fn a_manual_exec_provider_that_declares_a_write_command_is_written_through_secrets_put() {
        let mac = FakeMac::running();
        let gw = FakeGateway { release: Some(MANUAL_EXEC_WRITE_NUCLEO), ..FakeGateway::with(with_own_writer()) };
        let root = state_dir();
        connect_with(&mac, &gw, &root, &through("vault", "cuate/", true)).0.unwrap();
        assert_eq!(
            gw.puts.borrow().iter().map(|p| (p.0.as_str(), p.1.as_str())).collect::<Vec<_>>(),
            [("vault", "cuate/CUATE_TOKEN"), ("vault", "cuate/CUATE_HOOK_SECRET"), ("vault", "cuate/CUATE_HOOK_KEY")]
        );
        assert!(gw.secrets.borrow().is_empty(), "the secret store is not touched");
        assert_eq!(
            gw.config.borrow()["channels"]["imessage"]["cuate"]["tokenRef"],
            json!({"source": "exec", "provider": "vault", "id": "cuate/CUATE_TOKEN"})
        );
        let record = read_record(&root, "nucleo-gateway").unwrap().unwrap();
        assert_eq!(record.provider.map(|p| (p.alias, p.source)), Some(("vault".into(), "exec".into())));
    }

    #[test]
    fn refuses_a_manual_exec_write_on_a_gateway_older_than_the_release_that_has_it() {
        for release in [Some(SECRETS_PUT_NUCLEO), Some("0.0.1-dev.12"), None] {
            let mac = FakeMac::running();
            let gw = FakeGateway { release, ..FakeGateway::with(with_own_writer()) };
            let (r, _) = connect_with(&mac, &gw, &state_dir(), &through("vault", "", true));
            let err = r.unwrap_err().to_string();
            assert!(err.contains(MANUAL_EXEC_WRITE_NUCLEO) && err.contains("write command"), "{release:?}: {err}");
            assert!(!mac.calls().iter().any(|c| c.iter().any(|w| w == "create" || w == "add")), "nothing was made");
            assert!(gw.puts.borrow().is_empty());
            assert_eq!(*gw.config.borrow(), with_own_writer());
        }
    }

    #[test]
    fn a_plugin_provider_needs_no_release_newer_than_secrets_put() {
        let mac = FakeMac::running();
        let gw = FakeGateway { release: Some(SECRETS_PUT_NUCLEO), ..FakeGateway::with(with_vault()) };
        connect_with(&mac, &gw, &state_dir(), &through("onepassword", "Automation/Cuate/", true)).0.unwrap();
        assert_eq!(gw.puts.borrow().len(), 3);
    }

    #[test]
    fn a_failure_partway_through_a_secret_provider_revokes_the_token_and_says_what_stays() {
        let mac = FakeMac::running();
        let gw = FakeGateway { fail_put: Some(HOOK_KEY), ..FakeGateway::with(with_vault()) };
        let root = state_dir();
        let (r, out) = connect_with(&mac, &gw, &root, &through("onepassword", "Automation/Cuate/", true));
        assert!(r.unwrap_err().to_string().contains("refused Automation/Cuate/CUATE_HOOK_KEY"));
        assert_eq!(*gw.config.borrow(), with_vault());
        assert!(mac.tokens.borrow().contains(&("t2".into(), "agent".into(), false)), "the token is revoked");
        assert_eq!(*mac.hooks.borrow(), [("phone".to_string(), true)]);
        assert!(out.contains("left Automation/Cuate/CUATE_TOKEN, Automation/Cuate/CUATE_HOOK_SECRET"), "{out}");
        assert!(read_record(&root, "nucleo-gateway").unwrap().is_none());
    }

    #[test]
    fn status_and_disconnect_name_what_a_secret_provider_keeps() {
        let mac = FakeMac::running();
        let gw = FakeGateway::with(with_vault());
        let root = state_dir();
        connect_with(&mac, &gw, &root, &through("onepassword", "Automation/Cuate/", true)).0.unwrap();
        let record = read_record(&root, "nucleo-gateway").unwrap().unwrap();
        let mut out = vec![];
        assert!(block_on(status(&mac, &gw, &record, &mut |l| out.push(l.to_string()))).unwrap());
        let out = out.join("\n");
        assert!(out.contains("Automation/Cuate/CUATE_TOKEN") && out.contains("onepassword"), "{out}");
        let (r, out) = disconnect_with(&mac, &gw, &root, true);
        r.unwrap();
        assert!(out.contains("Left Automation/Cuate/CUATE_TOKEN"), "{out}");
        assert_eq!(*gw.config.borrow(), with_vault());
        assert!(read_record(&root, "nucleo-gateway").unwrap().is_none());
    }

    #[test]
    fn reads_cuates_status_help_and_launch_agent() {
        let mut seen = Observed::default();
        parse_status(
            "ok    com.azuretek.cuate.server: running, pid 9\nok    127.0.0.1:7447 answers\nwarn  the server started with \
             sending off, and the config now says on: service restart applies it\nok    installed 1.2.3 under /r, \
             updates on, last update: healthy 1.2.3 at x\nok    tailnet: https://m.example\n",
            SERVER_LABEL,
            &mut seen,
        );
        assert!(seen.running && seen.answers);
        assert_eq!(seen.port, Some(7447));
        assert_eq!(seen.sending, Some(false));
        assert_eq!((seen.installed.as_deref(), seen.updates.as_deref()), (Some("1.2.3"), Some("on")));
        assert_eq!(seen.tailnet.as_deref(), Some("https://m.example"));
        assert_eq!(parse_help(&help(false, false)), (strings(&["device", "tooling", "admin"]), None));
        assert_eq!(parse_help(&help(true, true)).1.as_deref(), Some("--allow"));
        assert!(parse_hook_allowlist(&help(true, true)));
        assert!(!parse_hook_allowlist(&help(true, false)));
        let s = parse_agent(&agent("/x/current/server/src/main.js").to_string()).unwrap();
        assert_eq!(s.cli.install_root.as_deref(), Some("/x"));
        assert_eq!(s.cli.data.as_deref(), Some(DATA));
        assert!(parse_agent(&json!({"Label": "x", "ProgramArguments": ["node", "other.js"]}).to_string()).is_err());
    }
}
