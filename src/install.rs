//! `nucleoctl install`: a home install on Docker, shown as a plan first and made only with `--apply`.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use serde_json::json;

use crate::runtime::{GatewaySpec, OneOff, Runtime, VolumeMount};
use crate::status;

pub const DEFAULT_NAME: &str = "nucleo-gateway";
pub const DEFAULT_VOLUME: &str = "nucleo-state";
pub const DEFAULT_LISTEN: &str = "127.0.0.1";
pub const DEFAULT_PORT: u16 = 18789;
/// The port the gateway listens on inside its container; `--port` chooses the host side.
const CONTAINER_PORT: u16 = 18789;
/// Labels on what nucleoctl creates, so later commands can tell an install of its own.
pub const LABEL_MANAGED: &str = "nucleoctl.managed";
pub const LABEL_VERSION: &str = "nucleoctl.version";
/// Where the config batch is copied into the one-off container, so the token never sits on a command line.
const BATCH_PATH: &str = "/tmp/nucleoctl-config.json";
const HEALTH_DEADLINE: Duration = Duration::from_secs(300);

/// The stop timeout a new install gets: short enough to stop cleanly where an instance is reclaimed at short notice.
pub const DEFAULT_STOP_TIMEOUT_S: i64 = 30;

pub struct Options {
    /// The channel the gateway is labelled to follow, so later updates follow it too.
    pub channel: crate::release::Channel,
    pub image: String,
    pub name: String,
    pub volume: String,
    pub listen: String,
    pub port: u16,
    /// Seconds the runtime waits after SIGTERM before it kills the gateway, told to the gateway as well.
    pub stop_timeout_s: i64,
}

impl Options {
    fn is_loopback(&self) -> bool {
        matches!(self.listen.as_str(), "127.0.0.1" | "::1" | "localhost")
    }

    /// The Control UI origins the gateway accepts: the loopback names, plus the listen address when it is a
    /// specific one. A wildcard listen cannot name the address other machines will use, so it adds nothing.
    fn origins(&self) -> Vec<String> {
        let mut origins = vec![format!("http://localhost:{}", self.port), format!("http://127.0.0.1:{}", self.port)];
        if !self.is_loopback() && self.listen != "0.0.0.0" && self.listen != "::" {
            origins.push(format!("http://{}:{}", self.listen, self.port));
        }
        origins
    }

    fn url(&self) -> String {
        let host = if self.is_loopback() || self.listen == "0.0.0.0" || self.listen == "::" {
            "localhost"
        } else {
            &self.listen
        };
        format!("http://{host}:{}/", self.port)
    }
}

/// Refuses to touch anything that is already there: an install, a container by the name, or a volume that
/// may hold a gateway's state.
pub async fn check<R: Runtime>(runtime: &R, options: &Options) -> anyhow::Result<()> {
    let existing = runtime.gateway_containers().await?;
    if !existing.is_empty() {
        let names: Vec<&str> = existing.iter().map(|c| c.name.as_str()).collect();
        bail!("an install already exists ({}); run nucleoctl status to see it", names.join(", "));
    }
    if runtime.container(&options.name).await?.is_some() {
        bail!("a container named {} already exists; pass --name to use another", options.name);
    }
    if runtime.volume_exists(&options.volume).await? {
        bail!(
            "the volume {} already exists and may hold a gateway's state, so nucleoctl will not write over it; \
             pass --volume to use another",
            options.volume
        );
    }
    Ok(())
}

/// What `--apply` will do, one line per step, in order.
pub fn plan(options: &Options) -> Vec<String> {
    let mut steps = vec![
        format!("Pull {}", options.image),
        format!("Create the volume {} for the gateway's state", options.volume),
        format!(
            "Write the gateway's config into it: local mode, sign-in with a new random token, and the Control UI \
             allowed from {}",
            options.origins().join(", ")
        ),
        format!(
            "Create the container {}: published on {}:{}, restarted unless stopped, NET_RAW and NET_ADMIN dropped, \
             no new privileges, no Docker socket, a stop timeout of {} s told to the gateway as OPENCLAW_STOP_TIMEOUT_MS",
            options.name, options.listen, options.port, options.stop_timeout_s
        ),
        "Start it and wait up to 5 minutes for its health check".into(),
        "Check that the new token signs in, then print the Control UI address".into(),
    ];
    if !options.is_loopback() {
        steps.push(format!(
            "Note: listening on {} lets other machines on that network reach the Control UI; they still need the token",
            options.listen
        ));
    }
    steps
}

#[derive(Debug)]
pub struct Installed {
    pub url: String,
}

/// Makes the install. Anything this run created is removed again if a later step fails.
pub async fn apply<R: Runtime>(runtime: &R, options: &Options, say: &mut dyn FnMut(&str)) -> anyhow::Result<Installed> {
    check(runtime, options).await?;
    say(&format!("Pulling {}", options.image));
    runtime.pull(&options.image, &mut |line| say(&format!("  {line}"))).await?;
    let home = image_home(runtime, &options.image).await?;
    let state = VolumeMount { name: options.volume.clone(), destination: format!("{home}/.openclaw") };

    say(&format!("Creating the volume {}", options.volume));
    runtime.create_volume(&options.volume, &labels()).await?;
    let made = make(runtime, options, &state, say).await;
    if made.is_err() {
        // The volume is new and the container, if it got that far, is ours; neither holds anything to keep.
        let mut removed = Vec::new();
        if runtime.container(&options.name).await.ok().flatten().is_some()
            && runtime.remove_container(&options.name).await.is_ok()
        {
            removed.push(format!("the container {}", options.name));
        }
        if runtime.remove_volume(&options.volume).await.is_ok() {
            removed.push(format!("the volume {}", options.volume));
        }
        if !removed.is_empty() {
            say(&format!("Removed what this run created: {}", removed.join(" and ")));
        }
    }
    made
}

async fn make<R: Runtime>(
    runtime: &R,
    options: &Options,
    state: &VolumeMount,
    say: &mut dyn FnMut(&str),
) -> anyhow::Result<Installed> {
    let token = new_token()?;
    say("Writing the gateway's config");
    let batch = json!([
        {"path": "gateway.mode", "value": "local"},
        {"path": "gateway.bind", "value": "lan"},
        {"path": "gateway.auth.mode", "value": "token"},
        {"path": "gateway.auth.token", "value": token},
        {"path": "gateway.controlUi.allowedOrigins", "value": options.origins()},
    ]);
    let written = runtime
        .run_once(&OneOff {
            image: options.image.clone(),
            command: cli(&["config", "set", "--batch-file", BATCH_PATH]),
            volumes: vec![state.clone()],
            user: None,
            files: vec![(BATCH_PATH.into(), serde_json::to_vec(&batch)?)],
        })
        .await?;
    if written.code != 0 {
        bail!("writing the config failed (exit {}): {}", written.code, written.stderr.trim());
    }

    say(&format!("Creating and starting the container {}", options.name));
    runtime
        .create_gateway(&GatewaySpec {
            name: options.name.clone(),
            image: options.image.clone(),
            command: cli(&["gateway", "--bind", "lan", "--port", &CONTAINER_PORT.to_string()]),
            volume: state.clone(),
            listen: options.listen.clone(),
            host_port: options.port,
            container_port: CONTAINER_PORT,
            stop_timeout_s: options.stop_timeout_s,
            labels: {
                let mut labels = labels();
                labels.insert(crate::release::LABEL_CHANNEL.into(), options.channel.to_string());
                labels
            },
        })
        .await?;
    runtime.start(&options.name).await?;

    say("Waiting for the health check");
    wait_healthy(runtime, &options.name, HEALTH_DEADLINE).await?;

    say("Checking that the token signs in");
    let url = format!("ws://127.0.0.1:{CONTAINER_PORT}");
    let signed_in = runtime
        .exec(&options.name, &cli(&["gateway", "call", "health", "--url", &url, "--token", &token, "--json"]), &[])
        .await?;
    if signed_in.code != 0 {
        bail!(
            "the gateway is healthy but refused its new token (exit {}): {}",
            signed_in.code,
            signed_in.stdout.trim()
        );
    }
    Ok(Installed { url: options.url() })
}

/// The gateway's own CLI, as the image runs it.
pub(crate) fn cli(args: &[&str]) -> Vec<String> {
    ["node", "dist/index.js"].iter().chain(args).map(|s| s.to_string()).collect()
}

pub(crate) fn labels() -> BTreeMap<String, String> {
    BTreeMap::from([(LABEL_MANAGED.into(), "true".into()), (LABEL_VERSION.into(), env!("CARGO_PKG_VERSION").into())])
}

/// The image user's home, where the gateway keeps its state, read from the image rather than assumed.
async fn image_home<R: Runtime>(runtime: &R, image: &str) -> anyhow::Result<String> {
    let out = runtime
        .run_once(&OneOff {
            image: image.into(),
            command: vec!["sh".into(), "-c".into(), "printf %s \"$HOME\"".into()],
            volumes: vec![],
            user: None,
            files: vec![],
        })
        .await?;
    let home = out.stdout.trim();
    if out.code != 0 || !home.starts_with('/') {
        bail!("could not read the image user's home directory (exit {}): {}", out.code, out.stderr.trim());
    }
    Ok(home.to_string())
}

pub(crate) async fn wait_healthy<R: Runtime>(runtime: &R, name: &str, deadline: Duration) -> anyhow::Result<()> {
    let start = Instant::now();
    loop {
        let detail = runtime.container(name).await?.ok_or_else(|| anyhow!("the container {name} disappeared"))?;
        match (detail.state.as_str(), detail.health.as_deref()) {
            ("running", Some("healthy") | None) => return Ok(()),
            ("running", Some("unhealthy")) => bail!("{name} is unhealthy; see docker logs {name}"),
            ("running", _) => {}
            (state, _) => bail!("{name} stopped ({state}) while starting; see docker logs {name}"),
        }
        if start.elapsed() >= deadline {
            bail!("{name} was still not healthy after {} seconds; see docker logs {name}", deadline.as_secs());
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// 32 random bytes from the operating system, as hex.
fn new_token() -> anyhow::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow!("no randomness for a token: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// The config file the gateway in container `name` reads, as its own CLI reports it (`config file`), so a
/// gateway that names its config with `OPENCLAW_CONFIG_PATH` or keeps its state in a bind mount is found too.
/// When the CLI names no absolute path, it is `openclaw.json` in the state volume mounted at a `.openclaw` directory.
pub(crate) async fn config_path<R: Runtime>(runtime: &R, name: &str) -> anyhow::Result<String> {
    let detail = runtime.container(name).await?.ok_or_else(|| anyhow!("there is no container named {name}"))?;
    let out = runtime.exec(name, &cli(&["config", "file"]), &[]).await?;
    if out.code == 0
        && let Some(path) = out.stdout.lines().map(str::trim).rfind(|l| !l.is_empty())
        && path.starts_with('/')
    {
        return Ok(path.to_string());
    }
    let state = detail.volumes.iter().find(|v| v.destination.ends_with("/.openclaw")).ok_or_else(|| {
        anyhow!("{name} has no state volume mounted at a .openclaw directory, and its CLI named no config file")
    })?;
    Ok(format!("{}/openclaw.json", state.destination))
}

/// `nucleoctl token`: the gateway's sign-in token, read from the config the gateway reads.
pub async fn token<R: Runtime>(runtime: &R, container: Option<&str>) -> anyhow::Result<String> {
    let name = match container {
        Some(name) => name.to_string(),
        None => status::find_the_gateway(runtime).await?,
    };
    let config = runtime.read_file(&name, &config_path(runtime, &name).await?).await?;
    let config: serde_json::Value = serde_json::from_slice(&config).context("reading the gateway's config")?;
    config["gateway"]["auth"]["token"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow!("{name}'s config holds no gateway.auth.token; it may sign in another way"))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::runtime::{Container, ContainerDetail, LocalImage, Recreate, RunOutput};

    /// Records every call and answers like a Docker engine that does what it is told.
    #[derive(Default)]
    struct Fake {
        calls: RefCell<Vec<String>>,
        existing: Vec<Container>,
        volume_exists: bool,
        config_exit: i64,
        sign_in_exit: i64,
        health: Option<&'static str>,
        one_offs: RefCell<Vec<OneOff>>,
        created: RefCell<Option<GatewaySpec>>,
        config_file: Vec<u8>,
        /// What the gateway's `config file` prints; nothing, as an older gateway's CLI would.
        config_file_path: String,
    }

    impl Runtime for Fake {
        async fn gateway_containers(&self) -> anyhow::Result<Vec<Container>> {
            Ok(self.existing.clone())
        }
        async fn container(&self, name: &str) -> anyhow::Result<Option<ContainerDetail>> {
            let created = self.created.borrow();
            Ok(created.as_ref().filter(|s| s.name == name).map(|s| ContainerDetail {
                name: s.name.clone(),
                state: "running".into(),
                health: self.health.map(str::to_string),
                volumes: vec![s.volume.clone()],
                ..Default::default()
            }))
        }
        async fn volume_sizes(&self) -> anyhow::Result<BTreeMap<String, i64>> {
            Ok(BTreeMap::new())
        }
        async fn logs_tail(&self, _: &str, _: usize) -> anyhow::Result<String> {
            unreachable!()
        }
        async fn create_from(
            &self,
            _: &crate::spec::Service,
            _: Option<&str>,
            _: &BTreeMap<String, String>,
        ) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn definition(&self, _: &str) -> anyhow::Result<crate::spec::Service> {
            unreachable!()
        }
        async fn exec_input(&self, _: &str, _: &[String], _: &[u8]) -> anyhow::Result<RunOutput> {
            unreachable!()
        }
        async fn env_names(&self, _: &str) -> anyhow::Result<Vec<crate::runtime::EnvName>> {
            unreachable!()
        }
        async fn env_matching(
            &self,
            _: &str,
            _: &std::collections::BTreeMap<String, String>,
        ) -> anyhow::Result<Vec<String>> {
            unreachable!()
        }
        async fn pull(&self, image: &str, progress: &mut dyn FnMut(&str)) -> anyhow::Result<()> {
            self.calls.borrow_mut().push(format!("pull {image}"));
            progress("Pull complete");
            Ok(())
        }
        async fn build(
            &self,
            _: Vec<u8>,
            _: &BTreeMap<String, String>,
            _: &mut dyn FnMut(&str),
        ) -> anyhow::Result<String> {
            unreachable!()
        }
        async fn tag(&self, _: &str, _: &str) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn volume_exists(&self, _: &str) -> anyhow::Result<bool> {
            Ok(self.volume_exists)
        }
        async fn create_volume(&self, name: &str, _: &BTreeMap<String, String>) -> anyhow::Result<()> {
            self.calls.borrow_mut().push(format!("create volume {name}"));
            Ok(())
        }
        async fn remove_volume(&self, name: &str) -> anyhow::Result<()> {
            self.calls.borrow_mut().push(format!("remove volume {name}"));
            Ok(())
        }
        async fn run_once(&self, spec: &OneOff) -> anyhow::Result<RunOutput> {
            self.one_offs.borrow_mut().push(spec.clone());
            if spec.command[0] == "sh" {
                return Ok(RunOutput { code: 0, stdout: "/srv/app".into(), ..Default::default() });
            }
            self.calls.borrow_mut().push("write config".into());
            Ok(RunOutput { code: self.config_exit, stderr: "bad config".into(), ..Default::default() })
        }
        async fn create_gateway(&self, spec: &GatewaySpec) -> anyhow::Result<()> {
            self.calls.borrow_mut().push(format!("create container {}", spec.name));
            *self.created.borrow_mut() = Some(spec.clone());
            Ok(())
        }
        async fn start(&self, name: &str) -> anyhow::Result<()> {
            self.calls.borrow_mut().push(format!("start {name}"));
            Ok(())
        }
        async fn stop(&self, _: &str) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn rename(&self, _: &str, _: &str) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn remove_container(&self, name: &str) -> anyhow::Result<()> {
            self.calls.borrow_mut().push(format!("remove container {name}"));
            Ok(())
        }
        async fn exec(&self, _: &str, command: &[String], _: &[String]) -> anyhow::Result<RunOutput> {
            self.calls.borrow_mut().push(format!("exec {}", command[2..command.len().min(5)].join(" ")));
            if command[2..] == ["config", "file"] {
                return Ok(RunOutput { code: 0, stdout: self.config_file_path.clone(), ..Default::default() });
            }
            Ok(RunOutput { code: self.sign_in_exit, ..Default::default() })
        }
        async fn read_file(&self, _: &str, path: &str) -> anyhow::Result<Vec<u8>> {
            self.calls.borrow_mut().push(format!("read {path}"));
            Ok(self.config_file.clone())
        }
        async fn local_image(&self, _: &str) -> anyhow::Result<Option<LocalImage>> {
            unreachable!()
        }
        async fn recreate(&self, _: &str, _: &str, _: &Recreate) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn sharing_network_of(&self, _: &str) -> anyhow::Result<Vec<String>> {
            unreachable!()
        }
    }

    #[test]
    fn installs_with_a_30_second_stop_timeout_told_to_the_gateway() {
        let plan = plan(&options()).join("\n");
        assert!(plan.contains("a stop timeout of 30 s told to the gateway as OPENCLAW_STOP_TIMEOUT_MS"), "{plan}");
        assert_eq!(DEFAULT_STOP_TIMEOUT_S, 30);
    }

    fn options() -> Options {
        Options {
            channel: crate::release::Channel::Dev,
            image: "ghcr.io/example/nucleo-gateway:1.2.3".into(),
            name: DEFAULT_NAME.into(),
            volume: DEFAULT_VOLUME.into(),
            listen: DEFAULT_LISTEN.into(),
            port: DEFAULT_PORT,
            stop_timeout_s: DEFAULT_STOP_TIMEOUT_S,
        }
    }

    fn healthy() -> Fake {
        Fake { health: Some("healthy"), ..Default::default() }
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap().block_on(future)
    }

    /// The token the install wrote into the gateway's config.
    fn written_token(fake: &Fake) -> String {
        let one_offs = fake.one_offs.borrow();
        let config = one_offs.iter().find(|o| o.command.contains(&"config".to_string())).unwrap();
        let batch: serde_json::Value = serde_json::from_slice(&config.files[0].1).unwrap();
        let op = batch.as_array().unwrap().iter().find(|op| op["path"] == "gateway.auth.token").unwrap();
        op["value"].as_str().unwrap().to_string()
    }

    #[test]
    fn installs_in_order_and_never_says_the_token() {
        let fake = healthy();
        let mut said = Vec::new();
        let installed = block_on(apply(&fake, &options(), &mut |s| said.push(s.to_string()))).unwrap();
        assert_eq!(
            *fake.calls.borrow(),
            [
                "pull ghcr.io/example/nucleo-gateway:1.2.3",
                "create volume nucleo-state",
                "write config",
                "create container nucleo-gateway",
                "start nucleo-gateway",
                "exec gateway call health",
            ]
        );
        assert_eq!(installed.url, "http://localhost:18789/");
        let token = written_token(&fake);
        assert_eq!(token.len(), 64);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(said.iter().any(|s| s == "  Pull complete"), "{said:?}");
        assert!(!said.iter().any(|s| s.contains(&token)), "the progress output carries the token");
        assert!(!format!("{installed:?}").contains(&token), "the result carries the token");
    }

    #[test]
    fn the_token_goes_into_a_file_never_onto_a_command_line_or_into_the_environment() {
        let fake = healthy();
        block_on(apply(&fake, &options(), &mut |_| {})).unwrap();
        let token = written_token(&fake);
        let one_offs = fake.one_offs.borrow();
        let config = one_offs.iter().find(|o| o.command.contains(&"config".to_string())).unwrap();
        assert!(!config.command.iter().any(|a| a.contains(&token)), "{:?}", config.command);
        assert_eq!(config.files[0].0, BATCH_PATH);
        let spec = fake.created.borrow().clone().unwrap();
        assert!(!spec.command.iter().any(|a| a.contains(&token)));
        assert_eq!(spec.volume.destination, "/srv/app/.openclaw", "state lives under the image user's home");
    }

    #[test]
    fn publishes_on_loopback_unless_told_otherwise_and_says_what_a_wider_listen_exposes() {
        let fake = healthy();
        block_on(apply(&fake, &options(), &mut |_| {})).unwrap();
        let spec = fake.created.borrow().clone().unwrap();
        assert_eq!((spec.listen.as_str(), spec.host_port, spec.container_port), ("127.0.0.1", 18789, 18789));
        assert!(!plan(&options()).iter().any(|s| s.starts_with("Note:")));
        let wide = Options { listen: "0.0.0.0".into(), ..options() };
        assert!(plan(&wide).last().unwrap().contains("other machines"));
        let lan = Options { listen: "192.0.2.10".into(), port: 8080, ..options() };
        assert_eq!(lan.origins(), ["http://localhost:8080", "http://127.0.0.1:8080", "http://192.0.2.10:8080"]);
        assert_eq!(lan.url(), "http://192.0.2.10:8080/");
    }

    #[test]
    fn refuses_to_touch_an_existing_install_container_or_volume() {
        let fake =
            Fake { existing: vec![Container { name: "home".into(), image: "x/nucleo-gateway:1".into() }], ..healthy() };
        let err = block_on(apply(&fake, &options(), &mut |_| {})).unwrap_err().to_string();
        assert!(err.contains("an install already exists (home)"), "{err}");
        let fake = Fake { volume_exists: true, ..healthy() };
        let err = block_on(apply(&fake, &options(), &mut |_| {})).unwrap_err().to_string();
        assert!(err.contains("will not write over it"), "{err}");
        assert!(fake.calls.borrow().is_empty(), "nothing is created: {:?}", fake.calls.borrow());
    }

    #[test]
    fn a_failure_after_the_volume_exists_removes_what_this_run_created() {
        let fake = Fake { config_exit: 1, ..healthy() };
        let err = block_on(apply(&fake, &options(), &mut |_| {})).unwrap_err().to_string();
        assert!(err.contains("writing the config failed") && err.contains("bad config"), "{err}");
        let calls = fake.calls.borrow();
        assert_eq!(calls.last().unwrap(), "remove volume nucleo-state", "no container was made, so none is removed");
        assert!(!calls.iter().any(|c| c.starts_with("remove container")), "{calls:?}");
    }

    #[test]
    fn an_unhealthy_gateway_or_a_refused_token_fails_the_install() {
        let fake = Fake { health: Some("unhealthy"), ..Default::default() };
        let err = block_on(apply(&fake, &options(), &mut |_| {})).unwrap_err().to_string();
        assert!(err.contains("unhealthy") && err.contains("docker logs"), "{err}");
        let calls = fake.calls.borrow();
        assert_eq!(calls[calls.len() - 2..], ["remove container nucleo-gateway", "remove volume nucleo-state"]);
        drop(calls);
        let fake = Fake { sign_in_exit: 1, ..healthy() };
        let err = block_on(apply(&fake, &options(), &mut |_| {})).unwrap_err().to_string();
        assert!(err.contains("refused its new token"), "{err}");
        assert!(fake.calls.borrow().iter().any(|c| c == "remove volume nucleo-state"));
    }

    #[test]
    fn tokens_are_new_each_time() {
        assert_ne!(new_token().unwrap(), new_token().unwrap());
    }

    #[test]
    fn token_reads_the_config_in_the_state_volume() {
        let fake = Fake {
            existing: vec![Container { name: DEFAULT_NAME.into(), image: "x/nucleo-gateway:1".into() }],
            config_file: br#"{"gateway":{"auth":{"mode":"token","token":"abc123"}}}"#.to_vec(),
            ..healthy()
        };
        *fake.created.borrow_mut() = Some(GatewaySpec {
            name: DEFAULT_NAME.into(),
            image: String::new(),
            command: vec![],
            volume: VolumeMount { name: DEFAULT_VOLUME.into(), destination: "/srv/app/.openclaw".into() },
            listen: String::new(),
            host_port: 0,
            container_port: 0,
            labels: BTreeMap::new(),
            stop_timeout_s: DEFAULT_STOP_TIMEOUT_S,
        });
        assert_eq!(block_on(token(&fake, None)).unwrap(), "abc123");
        assert!(fake.calls.borrow().contains(&"read /srv/app/.openclaw/openclaw.json".to_string()));
    }

    #[test]
    fn token_reads_the_config_file_the_gateway_names() {
        // A gateway that keeps its state in a bind mount of the home folder and names its config with
        // OPENCLAW_CONFIG_PATH has no volume at a .openclaw directory; its CLI says which file it reads.
        let fake = Fake {
            existing: vec![Container { name: DEFAULT_NAME.into(), image: "x/nucleo-gateway:1".into() }],
            config_file: br#"{"gateway":{"auth":{"mode":"token","token":"abc123"}}}"#.to_vec(),
            config_file_path: "/srv/app/home/.openclaw/openclaw.container.json\n".into(),
            ..healthy()
        };
        *fake.created.borrow_mut() = Some(GatewaySpec {
            name: DEFAULT_NAME.into(),
            image: String::new(),
            command: vec![],
            volume: VolumeMount { name: "home".into(), destination: "/srv/app/home".into() },
            listen: String::new(),
            host_port: 0,
            container_port: 0,
            labels: BTreeMap::new(),
            stop_timeout_s: DEFAULT_STOP_TIMEOUT_S,
        });
        assert_eq!(block_on(token(&fake, None)).unwrap(), "abc123");
        assert!(fake.calls.borrow().contains(&"read /srv/app/home/.openclaw/openclaw.container.json".to_string()));
    }
}
