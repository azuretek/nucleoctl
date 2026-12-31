//! `nucleoctl update` and `nucleoctl rollback`: move an install to another release, and back.
//!
//! One generation is kept for rollback: the old container, stopped and renamed `<name>-previous`, and a copy of
//! the state volume taken while the gateway was stopped, `<volume>-previous`. Every step leaves the install in a
//! state `rollback` can read, so an update that was interrupted partway can still be undone.
//!
//! The new container is made from every setting of the old one, with only the image changed, so an install
//! nucleoctl did not make (`--adopt`) keeps its environment, mounts, networks and limits. Containers that run in
//! the gateway's network namespace are recreated after it, since they lose their network whenever it restarts.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};

use crate::install::{LABEL_MANAGED, cli, labels, wait_healthy};
use crate::ready::{self, Gate};
use crate::runtime::{ContainerDetail, OneOff, Recreate, Runtime, VolumeMount};
use crate::status;

pub const PREVIOUS_SUFFIX: &str = "-previous";
pub const DEFAULT_HEALTH_DEADLINE_SECS: u64 = 900;
/// Written into the backup once the copy finished, so a partial copy is never restored.
const BACKUP_MARKER: &str = ".nucleoctl-backup-complete";
const FROM: &str = "/nucleoctl/from";
const TO: &str = "/nucleoctl/to";
/// The release label every Núcleo image carries.
/// The variable a gateway reads its stop deadline from, since it cannot ask a container runtime from inside.
pub const STOP_TIMEOUT_ENV: &str = "OPENCLAW_STOP_TIMEOUT_MS";
/// What Docker gives a container that names no stop timeout.
pub const DOCKER_DEFAULT_STOP_TIMEOUT_S: i64 = 10;
pub const IMAGE_VERSION: &str = "org.opencontainers.image.version";
/// How long a recreated sidecar must keep running after it started, so one that exits straight away is caught.
const SIDECAR_STEADY: Duration = if cfg!(test) { Duration::ZERO } else { Duration::from_secs(5) };
/// How many of a failed sidecar's last log lines an error shows.
const SIDECAR_LOG_LINES: usize = 20;
/// How many of a failed gateway's last log lines a rolled-back update reports.
const GATEWAY_LOG_LINES: usize = 30;
/// What a model probe asks; a model that answers at all passes.
const PROBE_PROMPT: &str = "Reply with exactly: pong";
/// How long a model probe waits for its answer.
const PROBE_DEADLINE: Duration = Duration::from_secs(120);
/// The labels Docker Compose puts on its containers. An adopted gateway's new container drops them, so Compose no
/// longer treats it as its own.
const COMPOSE_LABELS: &str = "com.docker.compose.";

pub struct UpdateOptions {
    pub container: Option<String>,
    pub image: String,
    pub health_deadline: Duration,
    /// How long the new gateway must stay ready after it first is, before the update calls it done.
    pub soak: Duration,
    pub auto_rollback: bool,
    pub allow_downgrade: bool,
    /// Take over a gateway nucleoctl did not make.
    pub adopt: bool,
    /// Copy the state volume before the update; off when the state is backed up another way.
    pub state_backup: bool,
    /// Environment variables to set in the new container. Only their names are ever shown.
    pub env: BTreeMap<String, String>,
    /// Environment variables the old container set that the new one leaves out.
    pub unset: Vec<String>,
    /// The channel the new container is labelled to follow; the old container's label stays when `None`.
    pub channel: Option<crate::release::Channel>,
    /// The new container's stop timeout in seconds; the old container's when `None`.
    pub stop_timeout_s: Option<i64>,
    /// A Compose file whose gateway section and sidecars the update applies.
    pub spec: Option<crate::spec::ComposeSpec>,
}

/// The stop timeout a new container gets: the one asked for, else the old container's, else the runtime's default.
fn stop_timeout_of(options: &UpdateOptions, detail: &ContainerDetail) -> i64 {
    options.stop_timeout_s.or(detail.stop_timeout_s).unwrap_or(DOCKER_DEFAULT_STOP_TIMEOUT_S)
}

/// A name a shell accepts for a variable: a letter or underscore, then letters, digits and underscores.
pub fn is_env_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Reads an environment file's `NAME=value` lines. Blank lines and lines starting with `#` are skipped, and a value
/// is taken as it is, quotes included. An error names the line, never its value.
pub fn parse_env(text: &str) -> anyhow::Result<BTreeMap<String, String>> {
    let mut env = BTreeMap::new();
    for (number, line) in text.lines().enumerate().map(|(i, l)| (i + 1, l)) {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            bail!("line {number} of the environment file is not NAME=value");
        };
        if !is_env_name(name) {
            bail!("line {number} of the environment file does not start with a variable name");
        }
        if env.insert(name.to_string(), value.to_string()).is_some() {
            bail!("{name} is set twice in the environment file");
        }
    }
    if env.is_empty() {
        bail!("the environment file sets nothing");
    }
    Ok(env)
}

/// An install checked and ready to update.
/// The label on a gateway an update from a Compose file made, naming the sidecars that update created, so a
/// rollback removes them.
pub const LABEL_SPEC_CREATED: &str = "nucleoctl.spec-created";

#[derive(Debug, Clone, PartialEq)]
enum SidecarAction {
    Create,
    /// Recreate from the file, naming the settings that change.
    Recreate(Vec<&'static str>),
    Keep,
}

#[derive(Debug, Clone)]
struct SidecarPlan {
    service: crate::spec::Service,
    action: SidecarAction,
    env: BTreeMap<String, String>,
    unset: Vec<String>,
}

/// What an update from a Compose file changes beyond the image and the stop timeout.
#[derive(Debug, Clone, Default)]
pub struct SpecPlan {
    gateway: crate::spec::Service,
    changes: Vec<&'static str>,
    env: BTreeMap<String, String>,
    unset: Vec<String>,
    sidecars: Vec<SidecarPlan>,
}

impl SpecPlan {
    fn changes_anything(&self) -> bool {
        !self.changes.is_empty()
            || !self.env.is_empty()
            || !self.unset.is_empty()
            || self.sidecars.iter().any(|s| s.action != SidecarAction::Keep)
    }

    fn created(&self) -> Vec<String> {
        self.sidecars.iter().filter(|s| s.action == SidecarAction::Create).map(|s| s.service.name.clone()).collect()
    }
}

/// Settles a container's environment against its definition in a file: a value written in the file is set, one
/// given by --env-file is set, a variable the container sets already keeps its value, and one it sets that the file
/// leaves out is unset. A variable with no value anywhere is refused.
async fn resolve_env<R: Runtime>(
    runtime: &R,
    container: &str,
    exists: bool,
    desired: &crate::spec::Service,
    literal: Option<&BTreeMap<String, String>>,
    from_file: &BTreeMap<String, String>,
) -> anyhow::Result<(BTreeMap<String, String>, Vec<String>)> {
    let running: Vec<String> = if exists {
        runtime
            .env_names(container)
            .await?
            .into_iter()
            .filter(|e| !e.from_image && e.name != STOP_TIMEOUT_ENV)
            .map(|e| e.name)
            .collect()
    } else {
        vec![]
    };
    let mut set = BTreeMap::new();
    for name in desired.environment.iter().filter(|n| n.as_str() != STOP_TIMEOUT_ENV) {
        if let Some(value) = literal.and_then(|l| l.get(name)) {
            set.insert(name.clone(), value.clone());
        } else if let Some(value) = from_file.get(name) {
            set.insert(name.clone(), value.clone());
        } else if !running.contains(name) {
            bail!(
                "{container}'s {name} has no value: the file writes none, --env-file sets none, and {container} does \
                 not set it now"
            );
        }
    }
    // A value the container already has is no change, so a file applied twice recreates nothing the second time.
    if exists {
        for name in runtime.env_matching(container, &set).await? {
            set.remove(&name);
        }
    }
    let unset = running.into_iter().filter(|n| !desired.environment.contains(n)).collect();
    Ok((set, unset))
}

/// The values --env-file gives for the variables a service lists.
fn env_for(options: &UpdateOptions, service: &crate::spec::Service) -> BTreeMap<String, String> {
    options.env.iter().filter(|(k, _)| service.environment.contains(k)).map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// Compares a Compose file with the gateway and the containers in its network, and works out what applying it
/// changes. A container in the gateway's network that the file leaves out is refused, never removed.
async fn plan_spec<R: Runtime>(
    runtime: &R,
    gateway: &str,
    spec: &crate::spec::ComposeSpec,
    options: &UpdateOptions,
) -> anyhow::Result<SpecPlan> {
    if spec.gateway.name != gateway {
        bail!(
            "the file's gateway is {} but the gateway being updated is {gateway}; set container_name: {gateway}",
            spec.gateway.name
        );
    }
    for name in options.env.keys() {
        if !spec.gateway.environment.contains(name) && !spec.sidecars.iter().any(|s| s.environment.contains(name)) {
            bail!("--env-file sets {name}, which no service in the file lists in its environment");
        }
    }
    let running = runtime.definition(gateway).await?;
    // The stop timeout is set and planned on its own, as --stop-timeout is.
    let changes =
        crate::spec::differences(&running, &spec.gateway).into_iter().filter(|c| *c != "stop_grace_period").collect();
    let (env, unset) = resolve_env(
        runtime,
        gateway,
        true,
        &spec.gateway,
        spec.literal_env.get(gateway),
        &env_for(options, &spec.gateway),
    )
    .await?;
    let extra: Vec<String> =
        sharing(runtime, gateway).await?.into_iter().filter(|c| !spec.sidecars.iter().any(|s| &s.name == c)).collect();
    if !extra.is_empty() {
        let (verb, it) = if extra.len() == 1 { ("runs", "it") } else { ("run", "them") };
        bail!(
            "{} {verb} in {gateway}'s network but the file does not list {it}; add {it} to the file, or remove {it} \
             yourself",
            extra.join(", ")
        );
    }
    let mut sidecars = vec![];
    for s in &spec.sidecars {
        let exists = runtime.container(&s.name).await?.is_some();
        let (env, unset) =
            resolve_env(runtime, &s.name, exists, s, spec.literal_env.get(&s.name), &env_for(options, s)).await?;
        let action = if exists {
            let running = runtime.definition(&s.name).await?;
            let mut changes = crate::spec::differences(&running, s);
            if running.image != s.image {
                changes.insert(0, "image");
            }
            if changes.is_empty() && env.is_empty() && unset.is_empty() {
                SidecarAction::Keep
            } else {
                SidecarAction::Recreate(changes)
            }
        } else {
            SidecarAction::Create
        };
        sidecars.push(SidecarPlan { service: s.clone(), action, env, unset });
    }
    Ok(SpecPlan { gateway: spec.gateway.clone(), changes, env, unset, sidecars })
}

/// Brings the sidecars a file declares into the gateway's network: a new one is created, a changed one is recreated
/// with its old copy kept for rollback, and an unchanged one is recreated as it is so it joins the new gateway.
async fn rejoin_spec<R: Runtime>(
    runtime: &R,
    spec: &SpecPlan,
    gateway: &str,
    deadline: Duration,
    say: &mut dyn FnMut(&str),
) -> anyhow::Result<()> {
    for sidecar in &spec.sidecars {
        let name = &sidecar.service.name;
        let kept = previous(name);
        match &sidecar.action {
            SidecarAction::Keep => {
                say(&format!("Recreating {name} to join {gateway}'s network"));
                rejoin_one(runtime, name, gateway).await?;
            }
            SidecarAction::Recreate(_) => {
                say(&format!("Recreating {name} from the file, keeping the old one as {kept}"));
                if runtime.container(name).await?.is_some() {
                    if runtime.container(&kept).await?.is_some() {
                        runtime.remove_container(&kept).await?;
                    }
                    if runtime.container(name).await?.is_some_and(|c| c.state == "running") {
                        runtime.stop(name).await?;
                    }
                    runtime.rename(name, &kept).await?;
                }
                let change = Recreate {
                    image: Some(sidecar.service.image.clone()),
                    network_of: Some(gateway.into()),
                    env: sidecar.env.clone(),
                    unset: sidecar.unset.clone(),
                    desired: Some(sidecar.service.clone()),
                    ..Default::default()
                };
                runtime.recreate(&kept, name, &change).await?;
                runtime.start(name).await?;
            }
            SidecarAction::Create => {
                say(&format!("Creating {name} from the file in {gateway}'s network"));
                if runtime.container(name).await?.is_none() {
                    runtime.create_from(&sidecar.service, Some(gateway), &sidecar.env).await?;
                }
                runtime.start(name).await?;
            }
        }
    }
    for sidecar in &spec.sidecars {
        say(&format!("Checking that {} stays running", sidecar.service.name));
        sidecar_up(runtime, &sidecar.service.name, deadline).await?;
    }
    Ok(())
}

pub struct Prepared {
    detail: ContainerDetail,
    /// The state volume to copy, or `None` when no copy is taken.
    state: Option<VolumeMount>,
    current: Option<String>,
    target: Option<String>,
    keeps_old_generation: bool,
    /// A locally built image, used as it is rather than pulled.
    local: bool,
    /// The image is on this engine already, whether it came from a registry or not.
    present: bool,
    sharing: Vec<String>,
    spec: Option<SpecPlan>,
}

#[derive(Debug)]
pub struct Updated {
    pub from: Option<String>,
    pub to: Option<String>,
}

fn previous(name: &str) -> String {
    format!("{name}{PREVIOUS_SUFFIX}")
}

/// The release an image reference names by its tag, such as `0.0.1-dev.138`.
pub fn version_of_image(image: &str) -> Option<String> {
    let reference = image.split('@').next()?;
    let i = reference.rfind(':')?;
    let tag = &reference[i + 1..];
    (!tag.contains('/') && !tag.is_empty()).then(|| tag.to_string())
}

/// Whether `version` is `needed` or a later release; a version that does not parse is never enough.
pub fn at_least(version: &str, needed: &str) -> bool {
    matches!((order(version), order(needed)), (Some(v), Some(n)) if v >= n)
}

/// A version as something that orders: `x.y.z` sorts after every `x.y.z-dev.N`.
fn order(version: &str) -> Option<(u64, u64, u64, u64)> {
    let (base, dev) = match version.split_once("-dev.") {
        Some((base, dev)) => (base, dev.parse().ok()?),
        None => (version, u64::MAX),
    };
    let mut parts = base.trim_start_matches('v').split('.').map(|p| p.parse::<u64>().ok());
    let version = (parts.next()??, parts.next()??, parts.next()??, dev);
    parts.next().is_none().then_some(version)
}

/// The Docker volume holding the gateway's state, when it is one.
fn state_of(detail: &ContainerDetail) -> Option<VolumeMount> {
    detail.volumes.iter().find(|v| v.destination.ends_with("/.openclaw")).cloned()
}

fn is_managed(detail: &ContainerDetail) -> bool {
    detail.labels.get(LABEL_MANAGED).map(String::as_str) == Some("true")
}

async fn managed<R: Runtime>(runtime: &R, container: Option<&str>, adopt: bool) -> anyhow::Result<ContainerDetail> {
    let name = match container {
        Some(name) => name.to_string(),
        None => status::find_the_gateway(runtime).await?,
    };
    let detail = runtime.container(&name).await?.ok_or_else(|| anyhow!("there is no container named {name}"))?;
    if !is_managed(&detail) && !adopt {
        bail!(
            "{name} was not made by nucleoctl; pass --adopt for nucleoctl to take it over, after which whatever made \
             it should no longer recreate it"
        );
    }
    Ok(detail)
}

/// The containers in the network namespace of either generation of `name`, by the names they run under, counting
/// one an interrupted run left under its kept name.
async fn sharing<R: Runtime>(runtime: &R, name: &str) -> anyhow::Result<Vec<String>> {
    let mut names = Vec::new();
    for gateway in [name.to_string(), previous(name)] {
        for container in runtime.sharing_network_of(&gateway).await? {
            let container = container.strip_suffix(PREVIOUS_SUFFIX).unwrap_or(&container).to_string();
            if !names.contains(&container) {
                names.push(container);
            }
        }
    }
    Ok(names)
}

/// Checks an update can start: a healthy install nucleoctl made, and a target that is neither the same release nor
/// an older one unless asked.
pub async fn prepare<R: Runtime>(runtime: &R, options: &UpdateOptions) -> anyhow::Result<Prepared> {
    let detail = managed(runtime, options.container.as_deref(), options.adopt).await?;
    if !ready::is_up(runtime, &detail).await {
        let mut health = detail.health.as_deref().map(|h| format!(", {h}")).unwrap_or_default();
        if detail.state == "running" && detail.health.as_deref() == Some("starting") {
            health.push_str(", not ready on /readyz");
        }
        bail!(
            "{} is not running and healthy ({}{health}); see nucleoctl status, and nucleoctl rollback if an update \
             did not finish",
            detail.name,
            detail.state
        );
    }
    let stale = stale_locks(runtime, &detail).await?;
    if !stale.is_empty() {
        let list: Vec<String> = stale
            .iter()
            .map(|l| {
                let pid = l.pid.map_or_else(|| "unknown".to_string(), |p| p.to_string());
                format!("{} (pid {pid}, created {})", l.path, l.created_at.as_deref().unwrap_or("at an unknown time"))
            })
            .collect();
        bail!(
            "{name} has lock files the running gateway did not write, so nothing renews them and the new gateway may \
             refuse to start on them: {}; inspect them with `docker exec {name} node dist/index.js gateway \
             recover-lock`, clear them as it says, and run the update again",
            list.join("; "),
            name = detail.name
        );
    }
    let state = match (state_of(&detail), options.state_backup) {
        (Some(volume), true) => Some(volume),
        (None, true) => bail!(
            "{} keeps its state outside a Docker volume, so nucleoctl cannot copy it before the update; back it up \
             another way, such as a filesystem snapshot, and pass --no-state-backup",
            detail.name
        ),
        (_, false) => None,
    };
    let current = detail.image_labels.get(IMAGE_VERSION).cloned();
    let image = runtime.local_image(&options.image).await?;
    let present = image.is_some();
    let local = image.as_ref().is_some_and(|i| !i.from_registry);
    // An image already here says its own version; otherwise its tag does until it is pulled.
    let target = image.and_then(|i| i.labels.get(IMAGE_VERSION).cloned()).or_else(|| version_of_image(&options.image));
    if options.env.contains_key(STOP_TIMEOUT_ENV) {
        bail!("{STOP_TIMEOUT_ENV} follows the container's stop timeout; set it with --stop-timeout instead");
    }
    for name in &options.unset {
        match runtime.env_names(&detail.name).await?.iter().find(|e| &e.name == name) {
            None => bail!("{} has no environment variable {name} to unset", detail.name),
            Some(e) if e.from_image => bail!("{name} comes from {}'s image, so it cannot be unset", detail.name),
            Some(_) => {}
        }
    }
    let spec = match &options.spec {
        Some(file) => Some(plan_spec(runtime, &detail.name, file, options).await?),
        None => None,
    };
    let spec_changes = spec.as_ref().is_some_and(SpecPlan::changes_anything);
    // A new stop timeout is a change of its own, so the same image is recreated for it.
    let new_stop = options.stop_timeout_s.is_some_and(|t| detail.stop_timeout_s != Some(t));
    if (detail.image == options.image || (current.is_some() && current == target))
        && options.env.is_empty()
        && options.unset.is_empty()
        && !new_stop
        && !spec_changes
    {
        if spec.is_some() {
            bail!("{} already runs {} and matches the file", detail.name, options.image);
        }
        bail!("{} already runs {}; pass --env-file or a new --stop-timeout to recreate it", detail.name, options.image);
    }
    if let (Some(from), Some(to)) = (current.as_deref().and_then(order), target.as_deref().and_then(order))
        && to < from
        && !options.allow_downgrade
    {
        bail!(
            "{} is older than the running {}; nucleoctl rollback returns to the version before the last update, \
             or pass --allow-downgrade to run older code over this state",
            target.as_deref().unwrap_or_default(),
            current.as_deref().unwrap_or_default()
        );
    }
    let keeps_old_generation = runtime.container(&previous(&detail.name)).await?.is_some()
        || match &state {
            Some(state) => runtime.volume_exists(&previous(&state.name)).await?,
            None => false,
        };
    let sharing = sharing(runtime, &detail.name).await?;
    Ok(Prepared { detail, state, current, target, keeps_old_generation, local, present, sharing, spec })
}

pub fn plan_update(prepared: &Prepared, options: &UpdateOptions) -> Vec<String> {
    let name = &prepared.detail.name;
    let versions = match (&prepared.current, &prepared.target) {
        (Some(current), Some(target)) if current == target => format!("staying at {current}"),
        (current, target) => format!(
            "from {} to {}",
            current.as_deref().unwrap_or("an unknown version"),
            target.as_deref().unwrap_or("an unknown version")
        ),
    };
    let mut steps = vec![if prepared.local {
        format!("Use the local image {} ({versions})", options.image)
    } else {
        if prepared.present {
            format!("Pull {} if the registry has it, else use the copy already here ({versions})", options.image)
        } else {
            format!("Pull {} ({versions})", options.image)
        }
    }];
    if prepared.keeps_old_generation {
        let mut kept = vec![previous(name)];
        kept.extend(prepared.state.as_ref().map(|s| previous(&s.name)));
        steps.push(format!("Delete what the last update kept for rollback: {}", kept.join(" and ")));
    }
    steps.push(format!("Stop {name}; the gateway is down from here until the new one is healthy"));
    steps.push(match &prepared.state {
        Some(state) => {
            format!("Copy the state volume {} into {} while it is stopped", state.name, previous(&state.name))
        }
        None => "Take no copy of the state (--no-state-backup): a rollback runs the old version on the state as the \
                 new one leaves it, so restore your own backup if the new version changed it"
            .into(),
    });
    steps.push(format!("Keep the old container as {}, stopped, for rollback", previous(name)));
    let mut create = format!(
        "Create {name} from {} with every setting of the old container: environment, mounts, networks, ports, \
         limits and restart policy",
        options.image
    );
    if !options.env.is_empty() {
        let names: Vec<&str> = options.env.keys().map(String::as_str).collect();
        create.push_str(&format!(", setting {} from the environment file", names.join(", ")));
    }
    if !options.unset.is_empty() {
        create.push_str(&format!(", leaving out {}", options.unset.join(", ")));
    }
    let stop = stop_timeout_of(options, &prepared.detail);
    create.push_str(&match (options.stop_timeout_s, prepared.detail.stop_timeout_s) {
        (Some(new), Some(old)) if new != old => format!(", a stop timeout of {new} s instead of {old} s"),
        (Some(new), None) => format!(", a stop timeout of {new} s instead of the runtime's default"),
        _ => format!(", the same stop timeout of {stop} s"),
    });
    create.push_str(&format!(", and {STOP_TIMEOUT_ENV}={} so the gateway sizes its shutdown to it", stop * 1000));
    if let Some(spec) = &prepared.spec {
        create.push_str(&if spec.changes.is_empty() {
            "; the file's gateway settings match these".to_string()
        } else {
            format!("; the file changes its {}", spec.changes.join(", "))
        });
        if !spec.env.is_empty() {
            let names: Vec<&str> = spec.env.keys().map(String::as_str).collect();
            create.push_str(&format!(", sets {}", names.join(", ")));
        }
        if !spec.unset.is_empty() {
            create.push_str(&format!(", leaves out {}", spec.unset.join(", ")));
        }
    }
    if !is_managed(&prepared.detail) {
        create.push_str("; it is labelled as nucleoctl's, without the Docker Compose labels of the old one");
    }
    steps.push(create);
    steps.push(format!(
        "Start it, wait up to {} minutes for it to report ready on /readyz (a channel already failing on the old one \
         does not hold it), then check its version and that it answers{}",
        options.health_deadline.as_secs().div_ceil(60),
        match options.soak.as_secs() {
            0 => String::new(),
            soak => format!(", and that it stays ready for {soak} seconds"),
        }
    ));
    if let Some(spec) = &prepared.spec {
        for sidecar in &spec.sidecars {
            let s = &sidecar.service.name;
            steps.push(match &sidecar.action {
                SidecarAction::Create => format!("Create {s} from the file in {name}'s network and check it stays running"),
                SidecarAction::Recreate(changes) => format!(
                    "Recreate {s} from the file ({}), keeping the old one as {} for rollback, and check it stays running",
                    if changes.is_empty() { "its environment".to_string() } else { changes.join(", ") },
                    previous(s)
                ),
                SidecarAction::Keep => format!("Recreate {s} as it is so it joins the new container, and check it stays running"),
            });
        }
    } else if !prepared.sharing.is_empty() {
        steps.push(format!(
            "Recreate {}, which {} in {name}'s network, so {} the new container, and check {} running",
            prepared.sharing.join(", "),
            if prepared.sharing.len() == 1 { "runs" } else { "run" },
            if prepared.sharing.len() == 1 { "it joins" } else { "they join" },
            if prepared.sharing.len() == 1 { "it stays" } else { "they stay" }
        ));
    }
    let mut rollback: String = if options.auto_rollback {
        "If it fails, roll back by itself: the old container and the state as it was before the update".into()
    } else {
        "If it fails, leave it for inspection; nucleoctl rollback returns to the old container and state".into()
    };
    if let Some(created) = prepared.spec.as_ref().map(SpecPlan::created).filter(|c| !c.is_empty()) {
        rollback.push_str(&format!(", removing {}", created.join(", ")));
    }
    steps.push(rollback);
    steps
}

pub async fn apply_update<R: Runtime>(
    runtime: &R,
    options: &UpdateOptions,
    say: &mut dyn FnMut(&str),
) -> anyhow::Result<Updated> {
    let prepared = prepare(runtime, options).await?;
    let name = prepared.detail.name.clone();
    if !prepared.local {
        say(&format!("Pulling {}", options.image));
        if let Err(err) = runtime.pull(&options.image, &mut |line| say(&format!("  {line}"))).await {
            // Some engines record a registry digest for an image built on the host, so a copy here is not always one
            // a registry has. A copy here of the tag asked for is that image, so it is used rather than failing.
            if !prepared.present {
                return Err(err);
            }
            say(&format!("Could not pull {} ({err:#}); using the copy already here", options.image));
        }
    }
    if prepared.keeps_old_generation {
        say("Deleting what the last update kept for rollback");
        if runtime.container(&previous(&name)).await?.is_some() {
            runtime.remove_container(&previous(&name)).await?;
        }
        if let Some(state) = &prepared.state
            && runtime.volume_exists(&previous(&state.name)).await?
        {
            runtime.remove_volume(&previous(&state.name)).await?;
        }
        for sidecar in &prepared.sharing {
            if runtime.container(&previous(sidecar)).await?.is_some() {
                runtime.remove_container(&previous(sidecar)).await?;
            }
        }
    }
    // New sidecar images are fetched while the gateway still runs, so none of that is downtime.
    for sidecar in prepared.spec.iter().flat_map(|s| &s.sidecars) {
        if sidecar.action != SidecarAction::Keep && runtime.local_image(&sidecar.service.image).await?.is_none() {
            say(&format!("Pulling {}", sidecar.service.image));
            runtime.pull(&sidecar.service.image, &mut |line| say(&format!("  {line}"))).await?;
        }
    }
    // Channels failing on the old gateway are not held against the new one, so they are read while it still runs.
    let gate = ready::baseline(runtime, &name).await;
    if let Gate::Channels(failing) = &gate
        && !failing.is_empty()
    {
        let failing: Vec<&str> = failing.iter().map(String::as_str).collect();
        say(&format!(
            "{name} reports {} failing before the update, so the new one is not held on it",
            failing.join(", ")
        ));
    }
    // From here the gateway is down, so a failure goes back to the old container.
    match swap(runtime, &prepared, options, &gate, say).await {
        Ok(()) => Ok(Updated { from: prepared.current, to: prepared.target }),
        Err(err) if options.auto_rollback => {
            let err = with_logs(runtime, &name, err).await;
            say(&format!("The update failed: {err:#}"));
            say("Rolling back");
            restore(runtime, &name, prepared.state.as_ref(), options.health_deadline, say)
                .await
                .with_context(|| format!("the update failed ({err:#}), and so did the rollback"))?;
            bail!("the update failed and was rolled back: {err:#}")
        }
        Err(err) => bail!(
            "the update failed: {err:#}. It is left as it is for inspection; nucleoctl rollback returns to the old \
             container and state"
        ),
    }
}

/// The failed new gateway's last log lines added to `err`, read before a rollback removes it. Nothing is added when
/// the update failed before the new container was made, because `name` is then still the old one.
async fn with_logs<R: Runtime>(runtime: &R, name: &str, err: anyhow::Error) -> anyhow::Error {
    let made = matches!(runtime.container(&previous(name)).await, Ok(Some(_)))
        && matches!(runtime.container(name).await, Ok(Some(_)));
    if !made {
        return err;
    }
    match runtime.logs_tail(name, GATEWAY_LOG_LINES).await.unwrap_or_default().trim() {
        "" => err,
        logs => anyhow!("{err:#}; the new gateway's last log lines:\n{logs}"),
    }
}

async fn swap<R: Runtime>(
    runtime: &R,
    prepared: &Prepared,
    options: &UpdateOptions,
    gate: &Gate,
    say: &mut dyn FnMut(&str),
) -> anyhow::Result<()> {
    let name = &prepared.detail.name;
    say(&format!("Stopping {name}"));
    runtime.stop(name).await?;
    if let Some(state) = &prepared.state {
        let backup = VolumeMount { name: previous(&state.name), destination: TO.into() };
        say(&format!("Copying {} into {}", state.name, backup.name));
        let backup_labels = BTreeMap::from([("nucleoctl.backup-of".into(), state.name.clone())]);
        runtime.create_volume(&backup.name, &backup_labels).await?;
        let copied = runtime
            .run_once(&OneOff {
                image: prepared.detail.image.clone(),
                command: shell(&format!("cp -a {FROM}/. {TO}/ && touch {TO}/{BACKUP_MARKER}")),
                volumes: vec![VolumeMount { name: state.name.clone(), destination: FROM.into() }, backup],
                user: Some("0:0".into()),
                files: vec![],
            })
            .await?;
        if copied.code != 0 {
            bail!("copying the state failed (exit {}): {}", copied.code, copied.stderr.trim());
        }
    }
    say(&format!("Keeping the old container as {}", previous(name)));
    runtime.rename(name, &previous(name)).await?;
    say(&format!("Creating and starting {name} from {}", options.image));
    let stop = stop_timeout_of(options, &prepared.detail);
    let (mut env, unset) = match &prepared.spec {
        Some(spec) => (spec.env.clone(), [spec.unset.clone(), options.unset.clone()].concat()),
        None => (options.env.clone(), options.unset.clone()),
    };
    env.insert(STOP_TIMEOUT_ENV.into(), (stop * 1000).to_string());
    let change = Recreate {
        image: Some(options.image.clone()),
        labels: {
            let mut labels = labels();
            if let Some(channel) = options.channel {
                labels.insert(crate::release::LABEL_CHANNEL.into(), channel.to_string());
            }
            if let Some(created) = prepared.spec.as_ref().map(SpecPlan::created).filter(|c| !c.is_empty()) {
                labels.insert(LABEL_SPEC_CREATED.into(), created.join(","));
            }
            labels
        },
        // What the last update created from a file is that update's to undo, never a later one's.
        drop_label_prefixes: vec![COMPOSE_LABELS.into(), LABEL_SPEC_CREATED.into()],
        network_of: None,
        env,
        unset,
        stop_timeout_s: Some(stop),
        desired: prepared.spec.as_ref().map(|s| s.gateway.clone()),
    };
    runtime.recreate(&previous(name), name, &change).await?;
    runtime.start(name).await?;
    say(&format!("Waiting for {name} to be ready"));
    ready::wait_ready(runtime, name, options.health_deadline, gate).await?;
    let running = runtime.container(name).await?.ok_or_else(|| anyhow!("{name} disappeared"))?;
    let version = running.image_labels.get(IMAGE_VERSION);
    if prepared.target.is_some() && version != prepared.target.as_ref() {
        bail!("{name} is ready but reports version {}", version.map(String::as_str).unwrap_or("none"));
    }
    answers(runtime, name).await?;
    if !options.soak.is_zero() {
        say(&format!("Checking that {name} stays ready for {} seconds", options.soak.as_secs()));
        ready::soak(runtime, name, options.soak, gate).await?;
    }
    match &prepared.spec {
        Some(spec) => rejoin_spec(runtime, spec, name, options.health_deadline, say).await,
        None => rejoin(runtime, &prepared.sharing, name, options.health_deadline, say).await,
    }
}

/// Recreates each container that ran in a gateway's network namespace so it joins the one running now, then checks
/// each comes up and stays up: a sidecar that exits leaves the gateway healthy and its tools broken.
async fn rejoin<R: Runtime>(
    runtime: &R,
    sharing: &[String],
    gateway: &str,
    deadline: Duration,
    say: &mut dyn FnMut(&str),
) -> anyhow::Result<()> {
    for container in sharing {
        say(&format!("Recreating {container} to join {gateway}'s network"));
        rejoin_one(runtime, container, gateway).await?;
    }
    for container in sharing {
        say(&format!("Checking that {container} stays running"));
        sidecar_up(runtime, container, deadline).await?;
    }
    Ok(())
}

/// Recreates one container as it is, in the network of the gateway running now.
async fn rejoin_one<R: Runtime>(runtime: &R, container: &str, gateway: &str) -> anyhow::Result<()> {
    let kept = previous(container);
    match (runtime.container(container).await?.is_some(), runtime.container(&kept).await?.is_some()) {
        // Left from an interrupted run: the new one was made, so the old copy only needs removing.
        (true, true) => runtime.remove_container(&kept).await?,
        (true, false) => runtime.rename(container, &kept).await?,
        (false, true) => {}
        (false, false) => bail!("{container} disappeared"),
    }
    if runtime.container(container).await?.is_none() {
        let change = Recreate { network_of: Some(gateway.into()), ..Default::default() };
        runtime.recreate(&kept, container, &change).await?;
    }
    runtime.start(container).await?;
    if runtime.container(&kept).await?.is_some() {
        runtime.remove_container(&kept).await?;
    }
    Ok(())
}

/// A sidecar is up when it is running, and healthy when it has a health check, and still running a moment later.
/// A failure names it and shows its last log lines.
async fn sidecar_up<R: Runtime>(runtime: &R, name: &str, deadline: Duration) -> anyhow::Result<()> {
    let up = async {
        wait_healthy(runtime, name, deadline).await?;
        tokio::time::sleep(SIDECAR_STEADY).await;
        match runtime.container(name).await? {
            Some(c) if c.state == "running" => Ok(()),
            Some(c) => bail!("{name} stopped ({}) after it started", c.state),
            None => bail!("{name} disappeared"),
        }
    }
    .await;
    let Err(err) = up else { return Ok(()) };
    let logs = runtime.logs_tail(name, SIDECAR_LOG_LINES).await.unwrap_or_default();
    match logs.trim() {
        "" => Err(err),
        logs => Err(anyhow!("{err:#}; its last log lines:\n{logs}")),
    }
}

/// Asks the gateway for one model turn through its own CLI, and says how it went: which model, and how long it
/// took or why it failed. A provider can fail for reasons no release causes, such as an exhausted quota, so the
/// result is for reporting and never fails an update.
pub async fn probe_model<R: Runtime>(runtime: &R, name: &str, model: Option<&str>) -> Result<String, String> {
    let mut args = vec!["infer", "model", "run", "--gateway", "--prompt", PROBE_PROMPT, "--json"];
    if let Some(model) = model {
        args.extend(["--model", model]);
    }
    let which = model.map_or_else(|| "the default model".to_string(), str::to_string);
    let started = std::time::Instant::now();
    match tokio::time::timeout(PROBE_DEADLINE, runtime.exec(name, &cli(&args), &[])).await {
        Err(_) => Err(format!("{which} did not answer within {} seconds", PROBE_DEADLINE.as_secs())),
        Ok(Err(err)) => Err(format!("asking {which}: {err:#}")),
        Ok(Ok(run)) if run.code == 0 => {
            Ok(format!("{which} answered in {:.1} seconds", started.elapsed().as_secs_f64()))
        }
        Ok(Ok(run)) => {
            let said = [run.stderr.as_str(), run.stdout.as_str()]
                .iter()
                .flat_map(|s| s.lines())
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("no message")
                .chars()
                .take(300)
                .collect::<String>();
            Err(format!("{which} did not answer (exit {}): {said}", run.code))
        }
    }
}

/// The gateway takes a request, signed in with its own configured token.
async fn answers<R: Runtime>(runtime: &R, name: &str) -> anyhow::Result<()> {
    let call = runtime.exec(name, &cli(&["gateway", "call", "health", "--json"]), &[]).await?;
    if call.code != 0 {
        bail!("{name} is ready but did not answer a request (exit {}): {}", call.code, call.stdout.trim());
    }
    Ok(())
}

/// A gateway lock file: its path inside the container, and what the gateway recorded in it.
#[derive(Debug, PartialEq, serde::Deserialize)]
struct Lock {
    path: String,
    pid: Option<i64>,
    #[serde(rename = "createdAt")]
    created_at: Option<String>,
}

/// Prints the gateway's lock files as JSON, run by the gateway's own Node inside its container. The lock folder is
/// found the way the gateway finds it: `tmp/openclaw-<uid>` in the state folder, which is `OPENCLAW_STATE_DIR` or
/// `~/.openclaw`.
const LOCKS_SCRIPT: &str = r#"const fs=require("fs"),path=require("path"),os=require("os");
const s=(process.env.OPENCLAW_STATE_DIR||"").trim();
const state=s?path.resolve(s.replace(/^~(?=$|[\\/])/,os.homedir())):path.join(os.homedir(),".openclaw");
const dir=path.join(state,"tmp","openclaw-"+process.getuid());
let names=[];try{names=fs.readdirSync(dir).filter(n=>n.endsWith(".lock")).sort()}catch{}
const out=[];
for(const n of names){try{const j=JSON.parse(fs.readFileSync(path.join(dir,n),"utf8"));
out.push({path:path.join(dir,n),pid:typeof j.pid==="number"?j.pid:null,createdAt:typeof j.createdAt==="string"?j.createdAt:null})}catch{}}
process.stdout.write(JSON.stringify(out));"#;

/// The lock files the running gateway did not write: created before its container started, so no process renews
/// them. A gateway can refuse to start on such a lock when it cannot prove the process that wrote it is gone.
async fn stale_locks<R: Runtime>(runtime: &R, detail: &ContainerDetail) -> anyhow::Result<Vec<Lock>> {
    let Some(started) = detail.started_at.as_deref().and_then(instant) else {
        return Ok(vec![]);
    };
    let run = runtime.exec(&detail.name, &["node".into(), "-e".into(), LOCKS_SCRIPT.into()], &[]).await?;
    if run.code != 0 {
        bail!("could not list {}'s lock files (exit {}): {}", detail.name, run.code, run.stderr.trim());
    }
    let locks: Vec<Lock> =
        serde_json::from_str(run.stdout.trim()).with_context(|| format!("reading {}'s lock files", detail.name))?;
    Ok(locks.into_iter().filter(|l| l.created_at.as_deref().and_then(instant).is_some_and(|at| at < started)).collect())
}

/// An RFC 3339 time in UTC as its whole seconds and nanoseconds, so Docker's nanosecond times and JavaScript's
/// millisecond times compare correctly.
fn instant(time: &str) -> Option<(String, u32)> {
    let time = time.strip_suffix('Z')?;
    let (whole, fraction) = time.split_once('.').unwrap_or((time, ""));
    if whole.len() != 19 || fraction.len() > 9 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((whole.to_string(), format!("{fraction:0<9}").parse().ok()?))
}

fn shell(script: &str) -> Vec<String> {
    vec!["sh".into(), "-c".into(), script.into()]
}

/// The install a rollback acts on: the named one, or the only one, counting one left mid-update with only its
/// kept container.
async fn rollback_target<R: Runtime>(runtime: &R, container: Option<&str>) -> anyhow::Result<String> {
    if let Some(name) = container {
        return Ok(name.to_string());
    }
    let gateways = runtime.gateway_containers().await?;
    let names: Vec<String> =
        gateways.iter().map(|c| c.name.strip_suffix(PREVIOUS_SUFFIX).unwrap_or(&c.name).to_string()).collect();
    match names.first() {
        Some(first) if names.iter().all(|n| n == first) => Ok(first.clone()),
        Some(_) => bail!("several installs found ({}); pass --container NAME", names.join(", ")),
        None => bail!("no Núcleo install found"),
    }
}

pub struct RollbackPlan {
    name: String,
    previous: ContainerDetail,
    state: Option<VolumeMount>,
    sharing: Vec<String>,
    /// Sidecars the last update created from a file, which a rollback removes.
    created: Vec<String>,
    /// Sidecars the last update changed from a file, which a rollback puts back from their kept copies.
    restored: Vec<String>,
}

/// The sidecars the update that made a gateway created from a file, from its label.
fn created_by(detail: Option<&ContainerDetail>) -> Vec<String> {
    detail
        .and_then(|c| c.labels.get(LABEL_SPEC_CREATED))
        .map(|l| l.split(',').filter(|s| !s.is_empty()).map(String::from).collect())
        .unwrap_or_default()
}

pub async fn prepare_rollback<R: Runtime>(runtime: &R, container: Option<&str>) -> anyhow::Result<RollbackPlan> {
    let name = rollback_target(runtime, container).await?;
    let Some(previous) = runtime.container(&previous(&name)).await? else {
        bail!("there is no earlier version of {name} kept to roll back to");
    };
    // An adopted gateway's kept container is the one nucleoctl took over; the one it made carries its label.
    let current = runtime.container(&name).await?;
    if !is_managed(&previous) && !current.as_ref().is_some_and(is_managed) {
        bail!("neither {name} nor {} was made by nucleoctl, so nucleoctl will not change them", previous.name);
    }
    let state = state_of(&previous);
    let created = created_by(current.as_ref());
    let sharing: Vec<String> = sharing(runtime, &name).await?.into_iter().filter(|s| !created.contains(s)).collect();
    let mut restored = vec![];
    for s in &sharing {
        if runtime.container(&self::previous(s)).await?.is_some() {
            restored.push(s.clone());
        }
    }
    Ok(RollbackPlan { name, previous, state, sharing, created, restored })
}

pub fn plan_rollback(plan: &RollbackPlan) -> Vec<String> {
    let version = plan.previous.image_labels.get(IMAGE_VERSION).map(String::as_str).unwrap_or("an unknown version");
    let mut steps = vec![
        format!("Remove {}, the container the last update made", plan.name),
        match &plan.state {
            Some(state) => format!(
                "Put the state back as it was before that update, from {}, when the update kept a copy; changes \
                 made since are lost",
                previous(&state.name)
            ),
            None => "Leave the state as it is: it is not in a Docker volume, so the update kept no copy of it".into(),
        },
        format!("Rename {} back to {} ({version}) and start it", plan.previous.name, plan.name),
        "Wait for it to report ready on /readyz, then check that it answers".into(),
    ];
    if !plan.sharing.is_empty() {
        let (verb, joins) = if plan.sharing.len() == 1 { ("runs", "it joins") } else { ("run", "they join") };
        steps.push(format!("Recreate {}, which {verb} in its network, so {joins} it", plan.sharing.join(", ")));
    }
    for s in &plan.created {
        steps.push(format!("Remove {s}, which the last update created from a file"));
    }
    for s in &plan.restored {
        steps.push(format!("Put {s} back from {}, as it was before that update", previous(s)));
    }
    steps
}

pub async fn apply_rollback<R: Runtime>(
    runtime: &R,
    plan: &RollbackPlan,
    deadline: Duration,
    say: &mut dyn FnMut(&str),
) -> anyhow::Result<()> {
    restore(runtime, &plan.name, plan.state.as_ref(), deadline, say).await
}

/// Returns `name` to its kept container and state. Safe at any point of an update: what the update had not done
/// yet is simply not undone.
async fn restore<R: Runtime>(
    runtime: &R,
    name: &str,
    state: Option<&VolumeMount>,
    deadline: Duration,
    say: &mut dyn FnMut(&str),
) -> anyhow::Result<()> {
    let kept = previous(name);
    let sharing = sharing(runtime, name).await?;
    let Some(old) = runtime.container(&kept).await? else {
        // The update stopped before it renamed the old container, so the old container still holds the name and
        // the state was only read, never written.
        say(&format!("Starting {name} again"));
        if runtime.container(name).await?.is_some_and(|c| c.state != "running") {
            runtime.start(name).await?;
        }
        ready::wait_ready(runtime, name, deadline, &Gate::Core).await?;
        answers(runtime, name).await?;
        return rejoin(runtime, &sharing, name, deadline, say).await;
    };
    for container in &sharing {
        if runtime.container(container).await?.is_some_and(|c| c.state == "running") {
            runtime.stop(container).await?;
        }
    }
    // What an update from a file did to the sidecars is undone first: those it created go, and those it changed
    // are put back from their kept copies.
    let created = created_by(runtime.container(name).await?.as_ref());
    for container in &created {
        if runtime.container(container).await?.is_some() {
            say(&format!("Removing {container}, which the update created"));
            runtime.remove_container(container).await?;
        }
    }
    let sharing: Vec<String> = sharing.into_iter().filter(|s| !created.contains(s)).collect();
    for container in &sharing {
        let kept = previous(container);
        if runtime.container(&kept).await?.is_some() {
            say(&format!("Putting {container} back from {kept}"));
            if runtime.container(container).await?.is_some() {
                runtime.remove_container(container).await?;
            }
            runtime.rename(&kept, container).await?;
        }
    }
    if runtime.container(name).await?.is_some() {
        say(&format!("Removing {name}"));
        runtime.remove_container(name).await?;
    }
    let Some(state) = state else {
        say("The state is not in a Docker volume and no copy was kept, so it stays as it is");
        return start_kept(runtime, name, &sharing, deadline, say).await;
    };
    let backup = VolumeMount { name: previous(&state.name), destination: FROM.into() };
    let complete = runtime.volume_exists(&backup.name).await?
        && runtime
            .run_once(&OneOff {
                image: old.image.clone(),
                command: shell(&format!("test -f {FROM}/{BACKUP_MARKER}")),
                volumes: vec![backup.clone()],
                user: Some("0:0".into()),
                files: vec![],
            })
            .await?
            .code
            == 0;
    if complete {
        say(&format!("Putting the state back from {}", backup.name));
        let restored = runtime
            .run_once(&OneOff {
                image: old.image.clone(),
                command: shell(&format!(
                    "find {TO} -mindepth 1 -delete && cp -a {FROM}/. {TO}/ && rm -f {TO}/{BACKUP_MARKER}"
                )),
                volumes: vec![backup.clone(), VolumeMount { name: state.name.clone(), destination: TO.into() }],
                user: Some("0:0".into()),
                files: vec![],
            })
            .await?;
        if restored.code != 0 {
            bail!("putting the state back failed (exit {}): {}", restored.code, restored.stderr.trim());
        }
    } else {
        // The copy never finished, and the new gateway only starts after it does, so the state was never written.
        say("The state was never changed, so it stays as it is");
    }
    start_kept(runtime, name, &sharing, deadline, say).await?;
    if runtime.volume_exists(&backup.name).await? {
        runtime.remove_volume(&backup.name).await?;
    }
    Ok(())
}

/// Puts the kept container back under `name`, starts it, and brings the containers in its network back with it.
async fn start_kept<R: Runtime>(
    runtime: &R,
    name: &str,
    sharing: &[String],
    deadline: Duration,
    say: &mut dyn FnMut(&str),
) -> anyhow::Result<()> {
    let kept = previous(name);
    say(&format!("Renaming {kept} back to {name} and starting it"));
    runtime.rename(&kept, name).await?;
    runtime.start(name).await?;
    ready::wait_ready(runtime, name, deadline, &Gate::Core).await?;
    answers(runtime, name).await?;
    rejoin(runtime, sharing, name, deadline, say).await
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::install::LABEL_VERSION;
    use crate::runtime::{Container, GatewaySpec, LocalImage, PortMapping, RunOutput};

    const OLD: &str = "ghcr.io/example/nucleo-gateway:0.0.1-dev.7";
    const NEW: &str = "ghcr.io/example/nucleo-gateway:0.0.1-dev.8";
    const BROKEN: &str = "ghcr.io/example/nucleo-gateway:0.0.1-dev.9";
    const HOME: &str = "/srv/app/.openclaw";
    /// A locally built image layered on NEW, as a household that adds its own tools would build.
    const LOCAL: &str = "nucleo-gateway:0.0.1-dev.8-local";
    const PROXY: &str = "example/socket-proxy:1";
    /// The id of the image a build in the test engine makes.
    const BUILT: &str = "sha256:b1d";
    /// When every running container in the test engine started, as Docker reports it.
    const STARTED: &str = "2026-12-16T19:02:46.695492263Z";

    #[derive(Clone, Default)]
    struct C {
        image: String,
        running: bool,
        labels: BTreeMap<String, String>,
        /// The container whose network this one runs in.
        network_of: Option<String>,
        /// Settings that must survive a recreate, standing in for env, mounts and limits.
        settings: Vec<String>,
        /// Whether the state is a Docker volume nucleoctl can copy, or a folder on the host.
        state_in_volume: bool,
        stop_timeout: Option<i64>,
        /// The definition a file gave it, when one did.
        definition: Option<crate::spec::Service>,
    }

    /// A small Docker engine: containers and volumes that the operations really change.
    #[derive(Default)]
    struct Engine {
        containers: RefCell<BTreeMap<String, C>>,
        volumes: RefCell<BTreeMap<String, Vec<String>>>,
        calls: RefCell<Vec<String>>,
        fail_copy: bool,
        /// The registry refuses every pull, as it does an image that was only ever built on the host.
        pull_fails: bool,
        /// The local build carries a registry digest, as some engines record for an image built on the host.
        registry_copy: bool,
        /// Stops the engine after this call, the way Ctrl-C would.
        interrupt_after: std::cell::Cell<Option<&'static str>>,
        /// What the gateway's lock listing prints; no lock files when empty.
        locks: RefCell<String>,
        /// The gateway's secret store: each name and its kind.
        pub(crate) store: RefCell<BTreeMap<String, String>>,
        /// Every command run with standard input, and what it was given.
        pub(crate) inputs: RefCell<Vec<(Vec<String>, Vec<u8>)>>,
        /// A model probe fails, as it does on a gateway with no provider.
        probe_fails: bool,
        /// The labels of the image a build makes, which it inherits from its FROM.
        built_labels: BTreeMap<String, String>,
        fail_build: bool,
        /// Sidecars exit straight after starting when the gateway they join runs anything but OLD.
        sidecar_fails_with_new: bool,
        /// How a gateway running each image answers /readyz; ready when it is not named.
        readiness: BTreeMap<String, Readiness>,
        /// The Docker health status a running image reports instead of healthy.
        health: BTreeMap<String, String>,
        /// How many times /readyz was asked of a gateway running each image.
        probes: RefCell<BTreeMap<String, usize>>,
    }

    /// How a test gateway answers /readyz.
    #[derive(Clone, Copy)]
    enum Readiness {
        /// Listens and stays alive, and never finishes starting.
        Never,
        /// Ready for the first `n` probes, then not, as a release that falls over just after it came up.
        For(usize),
        /// Its core is ready and this channel is failing.
        ChannelDown(&'static str),
    }

    fn managed_labels() -> BTreeMap<String, String> {
        BTreeMap::from([(LABEL_MANAGED.into(), "true".into()), (LABEL_VERSION.into(), "0.0.9".into())])
    }

    impl Engine {
        fn installed() -> Self {
            let engine = Engine::default();
            engine.containers.borrow_mut().insert(
                "nucleo-gateway".into(),
                C { image: OLD.into(), running: true, labels: managed_labels(), state_in_volume: true, ..C::default() },
            );
            engine.volumes.borrow_mut().insert("nucleo-state".into(), vec!["db@0.0.1-dev.7".into()]);
            engine
        }
        /// A gateway another tool made: compose labels, its state in a host folder, and a proxy in its network.
        fn adoptable() -> Self {
            let engine = Engine::default();
            let compose = BTreeMap::from([("com.docker.compose.project".into(), "home".into())]);
            engine.containers.borrow_mut().insert(
                "nucleo-gateway".into(),
                C {
                    image: OLD.into(),
                    running: true,
                    labels: compose.clone(),
                    settings: vec!["env SECRET".into(), "network internal".into(), "mount /srv/app".into()],
                    ..C::default()
                },
            );
            engine.containers.borrow_mut().insert(
                "socket-proxy".into(),
                C {
                    image: PROXY.into(),
                    running: true,
                    labels: compose,
                    network_of: Some("nucleo-gateway".into()),
                    ..C::default()
                },
            );
            engine
        }
        fn log(&self, call: String) -> anyhow::Result<()> {
            let stop = self.interrupt_after.get().is_some_and(|after| call.starts_with(after));
            self.calls.borrow_mut().push(call);
            if stop { Err(anyhow!("interrupted")) } else { Ok(()) }
        }
        fn running(&self, name: &str) -> Option<String> {
            self.containers.borrow().get(name).filter(|c| c.running).map(|c| c.image.clone())
        }
    }

    impl Runtime for Engine {
        async fn gateway_containers(&self) -> anyhow::Result<Vec<Container>> {
            Ok(self
                .containers
                .borrow()
                .iter()
                .filter(|(_, c)| crate::runtime::is_gateway_image(&c.image))
                .map(|(n, c)| Container { name: n.clone(), image: c.image.clone() })
                .collect())
        }
        async fn container(&self, name: &str) -> anyhow::Result<Option<ContainerDetail>> {
            Ok(self.containers.borrow().get(name).map(|c| ContainerDetail {
                name: name.into(),
                image: c.image.clone(),
                state: if c.running { "running" } else { "exited" }.into(),
                started_at: c.running.then(|| STARTED.into()),
                health: c.running.then(|| match self.health.get(&c.image) {
                    _ if c.image == BROKEN => "unhealthy".into(),
                    Some(health) => health.clone(),
                    None => "healthy".into(),
                }),
                image_labels: BTreeMap::from([(IMAGE_VERSION.into(), version_of(&c.image))]),
                volumes: if c.state_in_volume {
                    vec![VolumeMount { name: "nucleo-state".into(), destination: HOME.into() }]
                } else {
                    vec![]
                },
                labels: c.labels.clone(),
                command: vec!["node".into(), "dist/index.js".into(), "gateway".into()],
                port: Some(PortMapping { listen: "127.0.0.1".into(), host_port: 18789, container_port: 18789 }),
                stop_timeout_s: c.stop_timeout,
                ..Default::default()
            }))
        }
        async fn volume_sizes(&self) -> anyhow::Result<BTreeMap<String, i64>> {
            Ok(BTreeMap::new())
        }
        async fn pull(&self, image: &str, _: &mut dyn FnMut(&str)) -> anyhow::Result<()> {
            self.log(format!("pull {image}"))?;
            if self.pull_fails {
                bail!("pull access denied for {image}, repository does not exist");
            }
            Ok(())
        }
        async fn build(
            &self,
            context: Vec<u8>,
            args: &BTreeMap<String, String>,
            progress: &mut dyn FnMut(&str),
        ) -> anyhow::Result<String> {
            assert!(!context.is_empty());
            self.log(format!("build {args:?}"))?;
            if self.fail_build {
                bail!("The command '/bin/sh -c false' returned a non-zero code: 1");
            }
            progress("Step 1/2 : FROM example");
            Ok(BUILT.into())
        }
        async fn tag(&self, image: &str, reference: &str) -> anyhow::Result<()> {
            self.log(format!("tag {image} {reference}"))
        }
        async fn logs_tail(&self, name: &str, _: usize) -> anyhow::Result<String> {
            let image = self.containers.borrow().get(name).map(|c| c.image.clone()).unwrap_or_default();
            Ok(match name {
                "socket-proxy" => "proxy: cannot reach the engine\n".into(),
                _ if self.readiness.contains_key(&image) => "gateway: chat startup is still waiting\n".into(),
                _ => String::new(),
            })
        }
        async fn volume_exists(&self, name: &str) -> anyhow::Result<bool> {
            Ok(self.volumes.borrow().contains_key(name))
        }
        async fn create_volume(&self, name: &str, _: &BTreeMap<String, String>) -> anyhow::Result<()> {
            self.volumes.borrow_mut().insert(name.into(), vec![]);
            self.log(format!("create volume {name}"))
        }
        async fn remove_volume(&self, name: &str) -> anyhow::Result<()> {
            self.volumes.borrow_mut().remove(name);
            self.log(format!("remove volume {name}"))
        }
        async fn run_once(&self, spec: &OneOff) -> anyhow::Result<RunOutput> {
            assert_eq!(spec.user.as_deref(), Some("0:0"), "volume copies run as root to keep ownership");
            let script = &spec.command[2];
            let (from, to) = (spec.volumes[0].name.clone(), spec.volumes.get(1).map(|v| v.name.clone()));
            let mut volumes = self.volumes.borrow_mut();
            if script.starts_with("test -f") {
                let code = i64::from(!volumes[&from].contains(&BACKUP_MARKER.to_string()));
                return Ok(RunOutput { code, ..Default::default() });
            }
            let to = to.unwrap();
            if script.starts_with("cp -a") {
                if self.fail_copy {
                    return Ok(RunOutput { code: 1, stderr: "No space left on device".into(), ..Default::default() });
                }
                let mut copy = volumes[&from].clone();
                copy.push(BACKUP_MARKER.into());
                volumes.insert(to.clone(), copy);
                drop(volumes);
                self.log(format!("copy {from} to {to}"))?;
            } else {
                let restored = volumes[&from].iter().filter(|f| *f != BACKUP_MARKER).cloned().collect();
                volumes.insert(to.clone(), restored);
                drop(volumes);
                self.log(format!("restore {to} from {from}"))?;
            }
            Ok(RunOutput::default())
        }
        async fn create_gateway(&self, _: &GatewaySpec) -> anyhow::Result<()> {
            unreachable!("an update recreates from the old container's settings")
        }
        async fn start(&self, name: &str) -> anyhow::Result<()> {
            let mut containers = self.containers.borrow_mut();
            let mut exits = false;
            if let Some(gateway) = containers[name].network_of.clone() {
                // Joining a network namespace needs the container that owns it, running.
                let owner = containers.get(&gateway).filter(|g| g.running);
                let owner = owner.ok_or_else(|| anyhow!("{name} cannot join {gateway}, which is not running"))?;
                exits = self.sidecar_fails_with_new && owner.image != OLD;
            }
            let c = containers.get_mut(name).unwrap();
            c.running = !exits;
            if c.image != BROKEN && c.image != PROXY && c.state_in_volume {
                // Whatever version runs migrates the state to its own format, as a real upgrade does.
                self.volumes.borrow_mut().insert("nucleo-state".into(), vec![format!("db@{}", version_of(&c.image))]);
            }
            drop(containers);
            self.log(format!("start {name}"))
        }
        async fn stop(&self, name: &str) -> anyhow::Result<()> {
            self.containers.borrow_mut().get_mut(name).unwrap().running = false;
            self.log(format!("stop {name}"))
        }
        async fn rename(&self, name: &str, new_name: &str) -> anyhow::Result<()> {
            let c = self.containers.borrow_mut().remove(name).unwrap();
            self.containers.borrow_mut().insert(new_name.into(), c);
            self.log(format!("rename {name} {new_name}"))
        }
        async fn remove_container(&self, name: &str) -> anyhow::Result<()> {
            self.containers.borrow_mut().remove(name);
            self.log(format!("remove {name}"))
        }
        async fn exec(&self, name: &str, command: &[String], _: &[String]) -> anyhow::Result<RunOutput> {
            assert!(!command.contains(&"--token".to_string()), "the gateway signs in with its own config");
            if command[..2] == ["node", "-e"] && command[2].contains("/readyz") {
                assert_eq!(command[3], "18789", "the port the container publishes is the fallback");
                let image = self.containers.borrow()[name].image.clone();
                let asked = {
                    let mut probes = self.probes.borrow_mut();
                    let n = probes.entry(image.clone()).or_default();
                    *n += 1;
                    *n
                };
                let not_ready = r#"{"ready":false,"coreReady":false,"failing":["chat-startup"]}"#;
                let (status, body) = match self.readiness.get(&image) {
                    None => (200, r#"{"ready":true}"#.to_string()),
                    Some(Readiness::Never) => (503, not_ready.to_string()),
                    Some(Readiness::For(n)) if asked <= *n => (200, r#"{"ready":true}"#.to_string()),
                    Some(Readiness::For(_)) => (503, not_ready.to_string()),
                    Some(Readiness::ChannelDown(channel)) => {
                        (503, format!(r#"{{"ready":false,"coreReady":true,"failing":["{channel}"]}}"#))
                    }
                };
                let answer = serde_json::json!({ "port": 18789, "status": status, "body": body });
                return Ok(RunOutput { stdout: answer.to_string(), ..Default::default() });
            }
            if command.len() > 4 && command[2..5] == ["secrets", "store", "list"] {
                let entries: Vec<String> = self
                    .store
                    .borrow()
                    .iter()
                    .map(|(name, kind)| format!(r#"{{"name":"{name}","kind":"{kind}","allowedHosts":[]}}"#))
                    .collect();
                return Ok(RunOutput { stdout: format!("[{}]", entries.join(",")), ..Default::default() });
            }
            if command.len() > 4 && command[2..5] == ["secrets", "store", "rm"] {
                for name in command[5..].iter().filter(|a| !a.starts_with("--")) {
                    self.store.borrow_mut().remove(name);
                }
                return Ok(RunOutput::default());
            }
            if command.len() > 4 && command[2..5] == ["infer", "model", "run"] {
                self.calls.borrow_mut().push(format!("probe {}", command[5..].join(" ")));
                return Ok(if self.probe_fails {
                    RunOutput { code: 1, stderr: "\nNo model provider is configured.\n".into(), ..Default::default() }
                } else {
                    RunOutput::default()
                });
            }
            if command[..2] == ["node", "-e"] {
                let locks = self.locks.borrow();
                return Ok(RunOutput {
                    stdout: if locks.is_empty() { "[]".into() } else { locks.clone() },
                    ..Default::default()
                });
            }
            Ok(RunOutput::default())
        }
        async fn definition(&self, name: &str) -> anyhow::Result<crate::spec::Service> {
            let containers = self.containers.borrow();
            let c = containers.get(name).ok_or_else(|| anyhow!("no container {name}"))?;
            let mut d = c.definition.clone().unwrap_or_default();
            d.name = name.into();
            d.image = c.image.clone();
            Ok(d)
        }
        async fn create_from(
            &self,
            service: &crate::spec::Service,
            network_of: Option<&str>,
            env: &BTreeMap<String, String>,
        ) -> anyhow::Result<()> {
            let c = C {
                image: service.image.clone(),
                network_of: network_of.map(String::from),
                settings: env.iter().map(|(n, v)| format!("env {n}={v}")).collect(),
                definition: Some(service.clone()),
                ..C::default()
            };
            self.containers.borrow_mut().insert(service.name.clone(), c);
            self.log(format!("create {} from its definition", service.name))
        }
        async fn exec_input(&self, _: &str, command: &[String], input: &[u8]) -> anyhow::Result<RunOutput> {
            self.inputs.borrow_mut().push((command.to_vec(), input.to_vec()));
            let kind = command.iter().position(|a| a == "--kind").map(|i| command[i + 1].clone());
            match &command[2..5] {
                [a, b, c] if a == "secrets" && b == "store" && c == "set" => {
                    self.store.borrow_mut().insert(command[5].clone(), kind.unwrap_or_else(|| "secret".into()));
                }
                [a, b, c] if a == "secrets" && b == "store" && c == "import" => {
                    for line in String::from_utf8_lossy(input).lines() {
                        if let Some((name, _)) = line.split_once('=') {
                            self.store.borrow_mut().insert(name.into(), kind.clone().unwrap_or_else(|| "env".into()));
                        }
                    }
                }
                _ => {}
            }
            Ok(RunOutput::default())
        }
        async fn env_names(&self, name: &str) -> anyhow::Result<Vec<crate::runtime::EnvName>> {
            let containers = self.containers.borrow();
            let mut names = vec![crate::runtime::EnvName { name: "NUCLEO_VERSION".into(), from_image: true }];
            names.extend(containers[name].settings.iter().filter_map(|s| s.strip_prefix("env ")).map(|e| {
                crate::runtime::EnvName { name: e.split_once('=').map_or(e, |(n, _)| n).into(), from_image: false }
            }));
            Ok(names)
        }
        async fn env_matching(&self, name: &str, values: &BTreeMap<String, String>) -> anyhow::Result<Vec<String>> {
            let containers = self.containers.borrow();
            let settings = &containers[name].settings;
            Ok(values
                .iter()
                .filter(|(n, v)| settings.contains(&format!("env {n}={v}")))
                .map(|(n, _)| n.clone())
                .collect())
        }
        async fn read_file(&self, _: &str, _: &str) -> anyhow::Result<Vec<u8>> {
            unreachable!()
        }
        async fn local_image(&self, image: &str) -> anyhow::Result<Option<LocalImage>> {
            if image == BUILT {
                return Ok(Some(LocalImage { labels: self.built_labels.clone(), from_registry: false }));
            }
            Ok((image == LOCAL).then(|| LocalImage {
                labels: BTreeMap::from([(IMAGE_VERSION.into(), version_of(NEW))]),
                from_registry: self.registry_copy,
            }))
        }
        async fn recreate(&self, from: &str, name: &str, change: &Recreate) -> anyhow::Result<()> {
            let old = self.containers.borrow()[from].clone();
            let mut labels: BTreeMap<String, String> = old
                .labels
                .into_iter()
                .filter(|(k, _)| !change.drop_label_prefixes.iter().any(|p| k.starts_with(p)))
                .collect();
            labels.extend(change.labels.clone());
            let image = change.image.clone().unwrap_or(old.image);
            let mut settings = old.settings.clone();
            settings.retain(|s| {
                // As Docker's with_env does: a name being set replaces its old value, and an unset name goes.
                !change
                    .unset
                    .iter()
                    .chain(change.env.keys())
                    .any(|n| *s == format!("env {n}") || s.starts_with(&format!("env {n}=")))
            });
            settings.extend(change.env.iter().map(|(name, value)| format!("env {name}={value}")));
            let new = C {
                image: image.clone(),
                running: false,
                labels,
                network_of: change.network_of.clone().or(old.network_of),
                settings,
                stop_timeout: change.stop_timeout_s.or(old.stop_timeout),
                definition: change.desired.clone().or(old.definition.clone()),
                ..old
            };
            self.containers.borrow_mut().insert(name.into(), new);
            self.log(format!("create {name} from {image}"))
        }
        async fn sharing_network_of(&self, name: &str) -> anyhow::Result<Vec<String>> {
            Ok(self
                .containers
                .borrow()
                .iter()
                .filter(|(_, c)| c.network_of.as_deref() == Some(name))
                .map(|(n, _)| n.clone())
                .collect())
        }
    }

    /// The version an image runs: the locally built one carries the version of the release it is built on.
    fn version_of(image: &str) -> String {
        version_of_image(if image == LOCAL { NEW } else { image }).unwrap()
    }

    fn options(image: &str) -> UpdateOptions {
        UpdateOptions {
            container: None,
            image: image.into(),
            health_deadline: Duration::from_secs(5),
            soak: Duration::from_millis(30),
            auto_rollback: true,
            allow_downgrade: false,
            adopt: false,
            state_backup: true,
            env: BTreeMap::new(),
            unset: vec![],
            channel: None,
            stop_timeout_s: None,
            spec: None,
        }
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap().block_on(future)
    }

    fn state(engine: &Engine) -> Vec<String> {
        engine.volumes.borrow()["nucleo-state"].clone()
    }

    /// A folder holding a Dockerfile, removed when dropped.
    struct BuildDir(std::path::PathBuf);
    impl BuildDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("nucleoctl-update-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("Dockerfile"), "FROM example\n").unwrap();
            BuildDir(dir)
        }
    }
    impl Drop for BuildDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn builds_an_image_tagged_by_the_release_it_is_built_on_and_updates_to_it() {
        let dir = BuildDir::new("builds");
        let engine =
            Engine { built_labels: BTreeMap::from([(IMAGE_VERSION.into(), version_of(NEW))]), ..Engine::installed() };
        let args = BTreeMap::from([("BASE".to_string(), NEW.to_string())]);
        let mut steps = vec![];
        let tag = block_on(crate::build::build(&engine, &dir.0, &args, &mut |l| steps.push(l.to_string()))).unwrap();
        assert_eq!(tag, LOCAL);
        assert_eq!(steps, ["Step 1/2 : FROM example"]);
        assert_eq!(*engine.calls.borrow(), [format!("build {args:?}"), format!("tag {BUILT} {LOCAL}")]);
        assert_eq!(engine.running("nucleo-gateway").as_deref(), Some(OLD), "building changes no container");
        block_on(apply_update(&engine, &options(&tag), &mut |_| {})).unwrap();
        assert_eq!(engine.running("nucleo-gateway").as_deref(), Some(LOCAL));
    }

    #[test]
    fn a_failed_build_or_one_not_on_a_release_tags_nothing_and_changes_nothing() {
        let dir = BuildDir::new("fails");
        let failing = Engine { fail_build: true, ..Engine::installed() };
        let err = block_on(crate::build::build(&failing, &dir.0, &BTreeMap::new(), &mut |_| {})).unwrap_err();
        assert!(format!("{err:#}").contains("returned a non-zero code"), "{err:#}");
        assert_eq!(failing.calls.borrow().len(), 1, "{:?}", failing.calls.borrow());

        let unlabelled = Engine::installed();
        let err = block_on(crate::build::build(&unlabelled, &dir.0, &BTreeMap::new(), &mut |_| {})).unwrap_err();
        assert!(err.to_string().contains("not built on a Núcleo release"), "{err}");
        assert!(!unlabelled.calls.borrow().iter().any(|c| c.starts_with("tag ")), "{:?}", unlabelled.calls.borrow());
        assert_eq!(unlabelled.running("nucleo-gateway").as_deref(), Some(OLD));
    }

    #[test]
    fn reads_an_environment_file_and_never_echoes_a_value() {
        let env = parse_env("# keys\n\nAPI_KEY=abc=def\nEMPTY=\n_X1=\"quoted\"\n").unwrap();
        assert_eq!(
            env,
            BTreeMap::from([
                ("API_KEY".into(), "abc=def".into()),
                ("EMPTY".into(), String::new()),
                ("_X1".into(), "\"quoted\"".into()),
            ])
        );
        for (text, why) in [
            ("API_KEY\n", "line 1 of the environment file is not NAME=value"),
            ("1KEY=hunter2\n", "line 1 of the environment file does not start with a variable name"),
            ("A=hunter2\nA=hunter2\n", "A is set twice in the environment file"),
            ("# nothing\n", "the environment file sets nothing"),
        ] {
            let err = parse_env(text).unwrap_err().to_string();
            assert_eq!(err, why);
            assert!(!err.contains("hunter2"));
        }
    }

    #[test]
    fn changes_the_environment_on_the_same_image_and_rolls_it_back() {
        let engine = Engine::installed();
        let env = BTreeMap::from([("API_KEY".to_string(), "rotated-value".to_string())]);
        let rotate = UpdateOptions { env, ..options(OLD) };
        let prepared = block_on(prepare(&engine, &rotate)).unwrap();
        let plan = plan_update(&prepared, &rotate).join("\n");
        assert!(plan.contains("staying at 0.0.1-dev.7"), "{plan}");
        assert!(plan.contains("setting API_KEY from the environment file"), "{plan}");
        assert!(!plan.contains("rotated-value"), "{plan}");
        let updated = block_on(apply_update(&engine, &rotate, &mut |_| {})).unwrap();
        assert_eq!(updated.from, updated.to);
        assert_eq!(engine.running("nucleo-gateway").as_deref(), Some(OLD));
        assert!(engine.containers.borrow()["nucleo-gateway"].settings.contains(&"env API_KEY=rotated-value".into()));

        let plan = block_on(prepare_rollback(&engine, None)).unwrap();
        block_on(apply_rollback(&engine, &plan, Duration::from_secs(5), &mut |_| {})).unwrap();
        assert!(engine.containers.borrow()["nucleo-gateway"].settings.is_empty(), "the old environment is back");
    }

    #[test]
    fn a_sidecar_that_exits_after_the_update_rolls_it_back_and_is_named_with_its_log() {
        let engine = Engine { sidecar_fails_with_new: true, ..Engine::adoptable() };
        let plan = plan_update(&block_on(prepare(&engine, &adopting(LOCAL))).unwrap(), &adopting(LOCAL)).join("\n");
        assert!(plan.contains("and check it stays running"), "{plan}");
        let mut said = vec![];
        let err = block_on(apply_update(&engine, &adopting(LOCAL), &mut |l| said.push(l.to_string())))
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("the update failed and was rolled back"), "{err}");
        assert!(err.contains("socket-proxy stopped") && err.contains("proxy: cannot reach the engine"), "{err}");
        assert!(said.contains(&"Checking that socket-proxy stays running".to_string()), "{said:?}");
        let containers = engine.containers.borrow();
        assert!(containers["nucleo-gateway"].running && containers["nucleo-gateway"].image == OLD);
        assert!(containers["socket-proxy"].running, "back with the old gateway, the sidecar runs again");
    }

    #[test]
    fn unsets_a_variable_the_container_sets_and_rolls_it_back() {
        let engine = Engine::installed();
        engine.containers.borrow_mut().get_mut("nucleo-gateway").unwrap().settings =
            vec!["env API_KEY=kept".into(), "env LOG_LEVEL=debug".into()];
        let unset = UpdateOptions { unset: vec!["LOG_LEVEL".into()], ..options(OLD) };
        let plan = plan_update(&block_on(prepare(&engine, &unset)).unwrap(), &unset).join("\n");
        assert!(plan.contains("leaving out LOG_LEVEL") && !plan.contains("debug"), "{plan}");
        block_on(apply_update(&engine, &unset, &mut |_| {})).unwrap();
        assert_eq!(
            engine.containers.borrow()["nucleo-gateway"].settings,
            ["env API_KEY=kept", "env OPENCLAW_STOP_TIMEOUT_MS=10000"]
        );
        let plan = block_on(prepare_rollback(&engine, None)).unwrap();
        block_on(apply_rollback(&engine, &plan, Duration::from_secs(5), &mut |_| {})).unwrap();
        assert!(engine.containers.borrow()["nucleo-gateway"].settings.contains(&"env LOG_LEVEL=debug".into()));

        let missing = UpdateOptions { unset: vec!["NOT_SET".into()], ..options(OLD) };
        assert!(
            block_on(prepare(&engine, &missing)).err().unwrap().to_string().contains("no environment variable NOT_SET")
        );
        let inherited = UpdateOptions { unset: vec!["NUCLEO_VERSION".into()], ..options(OLD) };
        assert!(block_on(prepare(&engine, &inherited)).err().unwrap().to_string().contains("comes from"));
    }

    #[test]
    fn secret_values_reach_the_store_only_on_standard_input() {
        let engine = Engine::installed();
        block_on(crate::secrets::set(&engine, "nucleo-gateway", "OPENAI_API_KEY", "secret", b"hunter2")).unwrap();
        block_on(crate::secrets::import(&engine, "nucleo-gateway", b"LOG_LEVEL=debug\nSERVICE_TOKEN=hunter3\n", None))
            .unwrap();
        for (command, _) in engine.inputs.borrow().iter() {
            assert!(!command.iter().any(|a| a.contains("hunter")), "a value in the arguments: {command:?}");
        }
        assert_eq!(engine.inputs.borrow()[0].1, b"hunter2");
        let names: Vec<String> =
            block_on(crate::secrets::list(&engine, "nucleo-gateway")).unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["LOG_LEVEL", "OPENAI_API_KEY", "SERVICE_TOKEN"]);
        block_on(crate::secrets::remove(&engine, "nucleo-gateway", &["LOG_LEVEL".into()])).unwrap();
        assert!(!engine.store.borrow().contains_key("LOG_LEVEL"));
        assert!(block_on(crate::secrets::set(&engine, "nucleo-gateway", "EMPTY_TOKEN", "secret", b"")).is_err());
        assert!(block_on(crate::secrets::set(&engine, "nucleo-gateway", "lower", "secret", b"x")).is_err());
    }

    #[test]
    fn a_model_probe_names_the_model_and_reports_a_failure_without_failing() {
        let engine = Engine::installed();
        let ok = block_on(probe_model(&engine, "nucleo-gateway", None)).unwrap();
        assert!(ok.starts_with("the default model answered in"), "{ok}");
        let ok = block_on(probe_model(&engine, "nucleo-gateway", Some("example/model-1"))).unwrap();
        assert!(ok.starts_with("example/model-1 answered"), "{ok}");
        let calls = engine.calls.borrow().clone();
        assert!(calls[0].contains("--gateway --prompt") && !calls[0].contains("--model"), "{calls:?}");
        assert!(calls[1].ends_with("--model example/model-1"), "{calls:?}");
        let failing = Engine { probe_fails: true, ..Engine::installed() };
        let err = block_on(probe_model(&failing, "nucleo-gateway", None)).unwrap_err();
        assert_eq!(err, "the default model did not answer (exit 1): No model provider is configured.");
    }

    #[test]
    fn an_update_labels_the_gateway_with_its_channel_and_keeps_it_otherwise() {
        let engine = Engine::installed();
        let on_dev = UpdateOptions { channel: Some(crate::release::Channel::Dev), ..options(NEW) };
        block_on(apply_update(&engine, &on_dev, &mut |_| {})).unwrap();
        let label =
            |e: &Engine| e.containers.borrow()["nucleo-gateway"].labels.get(crate::release::LABEL_CHANNEL).cloned();
        assert_eq!(label(&engine).as_deref(), Some("dev"));
        let rotate = UpdateOptions { env: BTreeMap::from([("A".into(), "b".into())]), ..options(NEW) };
        block_on(apply_update(&engine, &rotate, &mut |_| {})).unwrap();
        assert_eq!(label(&engine).as_deref(), Some("dev"), "an update that names no channel keeps the label");
    }

    #[test]
    fn an_update_keeps_the_stop_timeout_or_changes_it_and_always_tells_the_gateway() {
        let engine = Engine::installed();
        engine.containers.borrow_mut().get_mut("nucleo-gateway").unwrap().stop_timeout = Some(30);
        let gateway = |e: &Engine| e.containers.borrow()["nucleo-gateway"].clone();
        let keep = options(NEW);
        let plan = plan_update(&block_on(prepare(&engine, &keep)).unwrap(), &keep).join("\n");
        assert!(plan.contains("the same stop timeout of 30 s, and OPENCLAW_STOP_TIMEOUT_MS=30000"), "{plan}");
        block_on(apply_update(&engine, &keep, &mut |_| {})).unwrap();
        assert_eq!(gateway(&engine).stop_timeout, Some(30));
        assert!(gateway(&engine).settings.contains(&"env OPENCLAW_STOP_TIMEOUT_MS=30000".to_string()));

        let change = UpdateOptions { stop_timeout_s: Some(45), allow_downgrade: true, ..options(OLD) };
        let plan = plan_update(&block_on(prepare(&engine, &change)).unwrap(), &change).join("\n");
        assert!(plan.contains("a stop timeout of 45 s instead of 30 s, and OPENCLAW_STOP_TIMEOUT_MS=45000"), "{plan}");
        block_on(apply_update(&engine, &change, &mut |_| {})).unwrap();
        assert_eq!(gateway(&engine).stop_timeout, Some(45));
        let set: Vec<String> = gateway(&engine).settings.into_iter().filter(|s| s.contains("STOP_TIMEOUT")).collect();
        assert_eq!(set, ["env OPENCLAW_STOP_TIMEOUT_MS=45000"], "the variable follows the timeout, never two of it");
    }

    #[test]
    fn a_new_stop_timeout_alone_recreates_the_same_image_and_the_same_one_is_refused() {
        let engine = Engine::installed();
        engine.containers.borrow_mut().get_mut("nucleo-gateway").unwrap().stop_timeout = Some(60);
        let same = UpdateOptions { stop_timeout_s: Some(60), ..options(OLD) };
        let err = block_on(prepare(&engine, &same)).err().unwrap().to_string();
        assert!(err.contains("already runs") && err.contains("--stop-timeout"), "{err}");
        let shorter = UpdateOptions { stop_timeout_s: Some(30), ..options(OLD) };
        let plan = plan_update(&block_on(prepare(&engine, &shorter)).unwrap(), &shorter).join("\n");
        assert!(plan.contains("a stop timeout of 30 s instead of 60 s"), "{plan}");
        block_on(apply_update(&engine, &shorter, &mut |_| {})).unwrap();
        let gateway = engine.containers.borrow()["nucleo-gateway"].clone();
        assert_eq!((gateway.image.as_str(), gateway.stop_timeout), (OLD, Some(30)));
        assert!(gateway.settings.contains(&"env OPENCLAW_STOP_TIMEOUT_MS=30000".to_string()));
    }

    #[test]
    fn the_stop_timeout_variable_is_refused_from_an_environment_file() {
        let engine = Engine::installed();
        let env = BTreeMap::from([("OPENCLAW_STOP_TIMEOUT_MS".to_string(), "5000".to_string())]);
        let err = block_on(prepare(&engine, &UpdateOptions { env, ..options(OLD) })).err().unwrap().to_string();
        assert!(err.contains("set it with --stop-timeout"), "{err}");
    }

    /// A file for the adoptable engine: the gateway with a published port, its proxy, and a new watcher sidecar.
    fn spec_file() -> crate::spec::ComposeSpec {
        use crate::spec::{PortEntry, Service};
        let gateway = Service {
            name: "nucleo-gateway".into(),
            image: NEW.into(),
            environment: vec!["SECRET".into()],
            ports: vec![PortEntry { host_ip: None, published: Some(18790), target: 18789, protocol: "tcp".into() }],
            ..Default::default()
        };
        let proxy = Service {
            name: "socket-proxy".into(),
            image: PROXY.into(),
            shares_gateway_network: true,
            ..Default::default()
        };
        let watcher = Service {
            name: "watcher".into(),
            image: "example/watcher:1".into(),
            environment: vec!["TOKEN".into()],
            shares_gateway_network: true,
            ..Default::default()
        };
        crate::spec::ComposeSpec {
            gateway,
            sidecars: vec![proxy, watcher],
            literal_env: BTreeMap::from([("watcher".into(), BTreeMap::from([("TOKEN".into(), "abc".into())]))]),
        }
    }

    #[test]
    fn a_file_applies_the_gateway_section_creates_a_sidecar_and_a_rollback_undoes_both() {
        let engine = Engine::adoptable();
        let opts = UpdateOptions { spec: Some(spec_file()), ..adopting(NEW) };
        let plan = plan_update(&block_on(prepare(&engine, &opts)).unwrap(), &opts).join("\n");
        assert!(plan.contains("the file changes its ports"), "{plan}");
        assert!(plan.contains("Create watcher from the file in nucleo-gateway's network"), "{plan}");
        assert!(plan.contains("Recreate socket-proxy as it is"), "{plan}");
        assert!(plan.contains("removing watcher"), "{plan}");
        block_on(apply_update(&engine, &opts, &mut |_| {})).unwrap();
        {
            let containers = engine.containers.borrow();
            let gw = &containers["nucleo-gateway"];
            assert_eq!(gw.definition.as_ref().unwrap().ports[0].published, Some(18790), "the file's port is applied");
            assert_eq!(gw.labels.get(LABEL_SPEC_CREATED).map(String::as_str), Some("watcher"));
            let watcher = &containers["watcher"];
            assert!(watcher.running && watcher.network_of.as_deref() == Some("nucleo-gateway"));
            assert_eq!(watcher.settings, ["env TOKEN=abc"]);
        }
        let again =
            block_on(prepare(&engine, &UpdateOptions { spec: Some(spec_file()), adopt: false, ..adopting(NEW) }))
                .err()
                .unwrap()
                .to_string();
        assert!(again.contains("matches the file"), "the same file applied twice changes nothing: {again}");
        let plan = block_on(prepare_rollback(&engine, None)).unwrap();
        let steps = plan_rollback(&plan).join("\n");
        assert!(steps.contains("Remove watcher, which the last update created from a file"), "{steps}");
        block_on(apply_rollback(&engine, &plan, Duration::from_secs(5), &mut |_| {})).unwrap();
        let containers = engine.containers.borrow();
        assert!(!containers.contains_key("watcher"), "the sidecar the update created is gone");
        assert_eq!(containers["nucleo-gateway"].image, OLD);
        assert!(containers["socket-proxy"].running);
    }

    #[test]
    fn a_changed_sidecar_keeps_its_old_copy_and_a_rollback_puts_it_back() {
        let engine = Engine::adoptable();
        let mut spec = spec_file();
        spec.sidecars.retain(|s| s.name == "socket-proxy");
        spec.sidecars[0].image = "example/socket-proxy:2".into();
        let opts = UpdateOptions { spec: Some(spec), ..adopting(NEW) };
        let plan = plan_update(&block_on(prepare(&engine, &opts)).unwrap(), &opts).join("\n");
        assert!(
            plan.contains("Recreate socket-proxy from the file (image), keeping the old one as socket-proxy-previous"),
            "{plan}"
        );
        block_on(apply_update(&engine, &opts, &mut |_| {})).unwrap();
        assert_eq!(engine.containers.borrow()["socket-proxy"].image, "example/socket-proxy:2");
        assert!(engine.containers.borrow().contains_key("socket-proxy-previous"));
        let plan = block_on(prepare_rollback(&engine, None)).unwrap();
        assert!(plan_rollback(&plan).join("\n").contains("Put socket-proxy back from socket-proxy-previous"));
        block_on(apply_rollback(&engine, &plan, Duration::from_secs(5), &mut |_| {})).unwrap();
        let containers = engine.containers.borrow();
        assert_eq!(containers["socket-proxy"].image, PROXY);
        assert!(!containers.contains_key("socket-proxy-previous"));
    }

    #[test]
    fn a_file_refuses_a_container_it_leaves_out_and_a_variable_with_no_value() {
        let engine = Engine::adoptable();
        let mut spec = spec_file();
        spec.sidecars.retain(|s| s.name == "watcher");
        let err =
            block_on(prepare(&engine, &UpdateOptions { spec: Some(spec), ..adopting(NEW) })).err().unwrap().to_string();
        assert!(err.contains("socket-proxy runs in nucleo-gateway's network but the file does not list it"), "{err}");
        let mut spec = spec_file();
        spec.literal_env.clear();
        let err =
            block_on(prepare(&engine, &UpdateOptions { spec: Some(spec), ..adopting(NEW) })).err().unwrap().to_string();
        assert!(err.contains("watcher's TOKEN has no value"), "{err}");
        let mut spec = spec_file();
        spec.gateway.environment.clear();
        let opts = UpdateOptions { spec: Some(spec), ..adopting(NEW) };
        let plan = plan_update(&block_on(prepare(&engine, &opts)).unwrap(), &opts).join("\n");
        assert!(plan.contains("leaves out SECRET"), "{plan}");
    }

    #[test]
    fn a_copy_here_with_a_registry_digest_is_used_when_the_pull_is_refused() {
        let engine = Engine { pull_fails: true, registry_copy: true, ..Engine::adoptable() };
        let plan = plan_update(&block_on(prepare(&engine, &adopting(LOCAL))).unwrap(), &adopting(LOCAL)).join("\n");
        assert!(plan.contains("if the registry has it, else use the copy already here"), "{plan}");
        let mut said = vec![];
        block_on(apply_update(&engine, &adopting(LOCAL), &mut |l| said.push(l.to_string()))).unwrap();
        assert!(
            said.iter().any(|l| l.starts_with("Could not pull") && l.ends_with("using the copy already here")),
            "{said:?}"
        );
        assert_eq!(engine.containers.borrow()["nucleo-gateway"].image, LOCAL);
        let engine = Engine { pull_fails: true, ..Engine::installed() };
        assert!(
            block_on(apply_update(&engine, &options(NEW), &mut |_| {})).is_err(),
            "with no copy here a refused pull fails"
        );
    }

    #[test]
    fn compares_docker_and_javascript_times() {
        let started = instant(STARTED).unwrap();
        assert!(instant("2026-12-16T19:02:46.695Z").unwrap() < started);
        assert!(instant("2026-12-16T19:02:46.696Z").unwrap() > started);
        assert!(instant("2026-10-17T08:00:00Z").unwrap() < started);
        assert_eq!(instant("2026-12-16T19:02:46+00:00"), None);
        assert_eq!(instant("yesterday"), None);
    }

    #[test]
    fn will_not_update_over_a_lock_the_running_gateway_did_not_write() {
        let engine = Engine::installed();
        *engine.locks.borrow_mut() = r#"[
            {"path":"/srv/app/.openclaw/tmp/openclaw-1000/gateway.state.lock","pid":7,"createdAt":"2026-12-16T19:02:53.430Z"},
            {"path":"/srv/app/.openclaw/tmp/openclaw-1000/gateway.b625da6a.lock","pid":7,"createdAt":"2026-10-17T08:00:00.000Z"}
        ]"#
        .into();
        let refused = block_on(apply_update(&engine, &options(NEW), &mut |_| {})).unwrap_err().to_string();
        assert!(refused.contains("gateway.b625da6a.lock (pid 7, created 2026-10-17T08:00:00.000Z)"), "{refused}");
        assert!(!refused.contains("gateway.state.lock"), "the running gateway's own lock is not stale: {refused}");
        assert!(refused.contains("recover-lock"), "{refused}");
        assert!(engine.calls.borrow().is_empty(), "nothing changes before the refusal: {:?}", engine.calls.borrow());
        assert_eq!(engine.running("nucleo-gateway").as_deref(), Some(OLD));

        *engine.locks.borrow_mut() = r#"[{"path":"/srv/app/.openclaw/tmp/openclaw-1000/gateway.state.lock","pid":7,"createdAt":"2026-12-16T19:02:53.430Z"}]"#.into();
        block_on(apply_update(&engine, &options(NEW), &mut |_| {})).unwrap();
        assert_eq!(engine.running("nucleo-gateway").as_deref(), Some(NEW));
    }

    #[test]
    fn updates_keeping_the_old_container_and_a_stopped_copy_of_the_state() {
        let engine = Engine::installed();
        let updated = block_on(apply_update(&engine, &options(NEW), &mut |_| {})).unwrap();
        assert_eq!((updated.from.as_deref(), updated.to.as_deref()), (Some("0.0.1-dev.7"), Some("0.0.1-dev.8")));
        assert_eq!(
            *engine.calls.borrow(),
            [
                format!("pull {NEW}"),
                "stop nucleo-gateway".into(),
                "create volume nucleo-state-previous".into(),
                "copy nucleo-state to nucleo-state-previous".into(),
                "rename nucleo-gateway nucleo-gateway-previous".into(),
                format!("create nucleo-gateway from {NEW}"),
                "start nucleo-gateway".into(),
            ]
        );
        assert_eq!(engine.running("nucleo-gateway").as_deref(), Some(NEW));
        assert_eq!(engine.volumes.borrow()["nucleo-state-previous"], ["db@0.0.1-dev.7", BACKUP_MARKER]);
        assert_eq!(state(&engine), ["db@0.0.1-dev.8"]);
    }

    #[test]
    fn rollback_returns_the_old_container_and_the_state_from_before_the_update() {
        let engine = Engine::installed();
        block_on(apply_update(&engine, &options(NEW), &mut |_| {})).unwrap();
        let plan = block_on(prepare_rollback(&engine, None)).unwrap();
        assert!(plan_rollback(&plan)[2].contains("(0.0.1-dev.7)"));
        engine.calls.borrow_mut().clear();
        block_on(apply_rollback(&engine, &plan, Duration::from_secs(5), &mut |_| {})).unwrap();
        assert_eq!(engine.running("nucleo-gateway").as_deref(), Some(OLD));
        assert!(!engine.containers.borrow().contains_key("nucleo-gateway-previous"));
        assert!(!engine.volumes.borrow().contains_key("nucleo-state-previous"), "the backup is used up");
        let calls = engine.calls.borrow();
        assert!(calls.contains(&"restore nucleo-state from nucleo-state-previous".to_string()), "{calls:?}");
        let restore = calls.iter().position(|c| c.starts_with("restore")).unwrap();
        let start = calls.iter().position(|c| c.starts_with("start")).unwrap();
        assert!(restore < start, "the old version never starts on the new version's state: {calls:?}");
        drop(calls);
        assert_eq!(
            block_on(prepare_rollback(&engine, None)).err().unwrap().to_string(),
            "there is no earlier version of nucleo-gateway kept to roll back to"
        );
    }

    #[test]
    fn a_new_version_that_never_gets_healthy_rolls_back_by_itself() {
        let engine = Engine::installed();
        let err = block_on(apply_update(&engine, &options(BROKEN), &mut |_| {})).unwrap_err().to_string();
        assert!(err.starts_with("the update failed and was rolled back") && err.contains("unhealthy"), "{err}");
        assert_eq!(engine.running("nucleo-gateway").as_deref(), Some(OLD));
        assert_eq!(state(&engine), ["db@0.0.1-dev.7"]);
        assert_eq!(engine.containers.borrow().len(), 1);
    }

    #[test]
    fn a_gateway_that_is_healthy_but_never_ready_is_rolled_back_at_the_deadline_with_the_check_and_its_logs() {
        let engine = Engine { readiness: BTreeMap::from([(NEW.into(), Readiness::Never)]), ..Engine::installed() };
        let options = UpdateOptions { health_deadline: Duration::from_millis(100), ..options(NEW) };
        let err = block_on(apply_update(&engine, &options, &mut |_| {})).unwrap_err().to_string();
        assert!(err.starts_with("the update failed and was rolled back"), "{err}");
        assert!(err.contains("was not ready by the deadline") && err.contains("chat-startup"), "{err}");
        assert!(err.contains("last log lines:\ngateway: chat startup is still waiting"), "{err}");
        assert_eq!(engine.running("nucleo-gateway").as_deref(), Some(OLD));
        assert_eq!(state(&engine), ["db@0.0.1-dev.7"]);
        assert_eq!(engine.containers.borrow().len(), 1);
    }

    #[test]
    fn a_gateway_that_stops_being_ready_during_the_soak_is_rolled_back() {
        let engine = Engine { readiness: BTreeMap::from([(NEW.into(), Readiness::For(1))]), ..Engine::installed() };
        // Long enough for two probes on any machine; the soak fails as soon as they miss, so it does not wait it out.
        let options = UpdateOptions { soak: Duration::from_secs(2), ..options(NEW) };
        let err = block_on(apply_update(&engine, &options, &mut |_| {})).unwrap_err().to_string();
        assert!(err.contains("was not ready during the soak") && err.contains("chat-startup"), "{err}");
        assert_eq!(engine.running("nucleo-gateway").as_deref(), Some(OLD));
        assert_eq!(state(&engine), ["db@0.0.1-dev.7"]);
    }

    #[test]
    fn an_update_starts_from_a_gateway_docker_still_calls_starting_once_it_says_it_is_ready() {
        let engine = Engine { health: BTreeMap::from([(OLD.into(), "starting".into())]), ..Engine::installed() };
        block_on(apply_update(&engine, &options(NEW), &mut |_| {})).unwrap();
        assert_eq!(engine.running("nucleo-gateway").as_deref(), Some(NEW));

        let engine = Engine {
            health: BTreeMap::from([(OLD.into(), "starting".into())]),
            readiness: BTreeMap::from([(OLD.into(), Readiness::Never)]),
            ..Engine::installed()
        };
        let err = block_on(prepare(&engine, &options(NEW))).err().unwrap().to_string();
        assert!(err.contains("is not running and healthy (running, starting, not ready on /readyz)"), "{err}");
        assert_eq!(engine.running("nucleo-gateway").as_deref(), Some(OLD));
    }

    #[test]
    fn with_no_soak_a_gateway_is_done_once_it_is_ready() {
        let engine = Engine { readiness: BTreeMap::from([(NEW.into(), Readiness::For(1))]), ..Engine::installed() };
        let options = UpdateOptions { soak: Duration::ZERO, ..options(NEW) };
        block_on(apply_update(&engine, &options, &mut |_| {})).unwrap();
        assert_eq!(engine.running("nucleo-gateway").as_deref(), Some(NEW));
        assert_eq!(engine.probes.borrow()[NEW], 1, "nothing asks again once it is ready");
    }

    #[test]
    fn a_gateway_ready_before_docker_calls_it_healthy_is_admitted_without_waiting_for_docker() {
        let engine = Engine { health: BTreeMap::from([(NEW.into(), "starting".into())]), ..Engine::installed() };
        let mut said = vec![];
        block_on(apply_update(&engine, &options(NEW), &mut |l| said.push(l.to_string()))).unwrap();
        assert_eq!(engine.running("nucleo-gateway").as_deref(), Some(NEW));
        assert!(said.iter().any(|l| l.starts_with("Checking that nucleo-gateway stays ready")), "{said:?}");
    }

    #[test]
    fn a_channel_already_down_does_not_hold_the_update_and_one_the_release_breaks_does() {
        let down = BTreeMap::from([
            (OLD.into(), Readiness::ChannelDown("discord")),
            (NEW.into(), Readiness::ChannelDown("discord")),
        ]);
        let engine = Engine { readiness: down, ..Engine::installed() };
        let mut said = vec![];
        block_on(apply_update(&engine, &options(NEW), &mut |l| said.push(l.to_string()))).unwrap();
        assert_eq!(engine.running("nucleo-gateway").as_deref(), Some(NEW));
        assert!(said.iter().any(|l| l.contains("reports discord failing before the update")), "{said:?}");

        let engine = Engine {
            readiness: BTreeMap::from([(NEW.into(), Readiness::ChannelDown("telegram"))]),
            ..Engine::installed()
        };
        let options = UpdateOptions { health_deadline: Duration::from_millis(100), ..options(NEW) };
        let err = block_on(apply_update(&engine, &options, &mut |_| {})).unwrap_err().to_string();
        assert!(err.contains("was not ready by the deadline") && err.contains("telegram"), "{err}");
        assert_eq!(engine.running("nucleo-gateway").as_deref(), Some(OLD));
    }

    #[test]
    fn with_no_rollback_a_failed_update_is_left_for_inspection_and_rollback_finishes_it() {
        let engine = Engine::installed();
        let options = UpdateOptions { auto_rollback: false, ..options(BROKEN) };
        let err = block_on(apply_update(&engine, &options, &mut |_| {})).unwrap_err().to_string();
        assert!(err.contains("left as it is") && err.contains("nucleoctl rollback"), "{err}");
        assert_eq!(engine.running("nucleo-gateway").as_deref(), Some(BROKEN));
        let plan = block_on(prepare_rollback(&engine, None)).unwrap();
        block_on(apply_rollback(&engine, &plan, Duration::from_secs(5), &mut |_| {})).unwrap();
        assert_eq!(engine.running("nucleo-gateway").as_deref(), Some(OLD));
    }

    #[test]
    fn a_failed_copy_goes_back_to_the_untouched_old_container() {
        let engine = Engine { fail_copy: true, ..Engine::installed() };
        let err = block_on(apply_update(&engine, &options(NEW), &mut |_| {})).unwrap_err().to_string();
        assert!(err.contains("No space left on device"), "{err}");
        assert_eq!(engine.running("nucleo-gateway").as_deref(), Some(OLD));
        assert_eq!(state(&engine), ["db@0.0.1-dev.7"]);
    }

    #[test]
    fn an_update_interrupted_at_any_step_can_be_rolled_back() {
        for step in ["stop", "create volume", "copy", "rename", "create nucleo-gateway", "start"] {
            let engine = Engine::installed();
            engine.interrupt_after.set(Some(step));
            let options = UpdateOptions { auto_rollback: false, ..options(NEW) };
            assert!(block_on(apply_update(&engine, &options, &mut |_| {})).is_err(), "{step}");
            engine.interrupt_after.set(None);
            let recovered = async {
                match prepare_rollback(&engine, None).await {
                    Ok(plan) => apply_rollback(&engine, &plan, Duration::from_secs(5), &mut |_| {}).await,
                    // Interrupted before the old container was renamed: it only needs starting again.
                    Err(_) => {
                        restore(
                            &engine,
                            "nucleo-gateway",
                            Some(&VolumeMount { name: "nucleo-state".into(), destination: HOME.into() }),
                            Duration::from_secs(5),
                            &mut |_| {},
                        )
                        .await
                    }
                }
            };
            block_on(recovered).unwrap_or_else(|e| panic!("after {step}: {e:#}"));
            assert_eq!(engine.running("nucleo-gateway").as_deref(), Some(OLD), "after {step}");
            assert_eq!(state(&engine), ["db@0.0.1-dev.7"], "after {step}");
        }
    }

    #[test]
    fn refuses_the_same_release_an_older_one_and_an_install_it_did_not_make() {
        let engine = Engine::installed();
        let err = |o: UpdateOptions| block_on(prepare(&engine, &o)).err().unwrap().to_string();
        assert!(err(options(OLD)).contains("already runs"));
        let older = "ghcr.io/example/nucleo-gateway:0.0.1-dev.6";
        assert!(err(options(older)).contains("--allow-downgrade"));
        assert!(block_on(prepare(&engine, &UpdateOptions { allow_downgrade: true, ..options(older) })).is_ok());
        engine.containers.borrow_mut().get_mut("nucleo-gateway").unwrap().labels.clear();
        assert!(err(options(NEW)).contains("pass --adopt"));
    }

    #[test]
    fn the_next_update_replaces_the_generation_kept_by_the_last_one() {
        let engine = Engine::installed();
        block_on(apply_update(&engine, &options(NEW), &mut |_| {})).unwrap();
        let next = "ghcr.io/example/nucleo-gateway:0.0.2";
        let prepared = block_on(prepare(&engine, &options(next))).unwrap();
        assert!(plan_update(&prepared, &options(next))[1].starts_with("Delete what the last update kept"));
        block_on(apply_update(&engine, &options(next), &mut |_| {})).unwrap();
        assert_eq!(engine.containers.borrow()["nucleo-gateway-previous"].image, NEW);
        assert_eq!(engine.volumes.borrow()["nucleo-state-previous"], ["db@0.0.1-dev.8", BACKUP_MARKER]);
    }

    fn adopting(image: &str) -> UpdateOptions {
        UpdateOptions { adopt: true, state_backup: false, ..options(image) }
    }

    #[test]
    fn adopts_a_gateway_it_did_not_make_keeping_every_setting_and_its_network_sharers() {
        let engine = Engine::adoptable();
        let prepared = block_on(prepare(&engine, &adopting(LOCAL))).unwrap();
        let plan = plan_update(&prepared, &adopting(LOCAL)).join("\n");
        assert!(plan.contains("Use the local image") && plan.contains("Take no copy of the state"), "{plan}");
        assert!(plan.contains("without the Docker Compose labels") && plan.contains("Recreate socket-proxy"), "{plan}");
        let updated = block_on(apply_update(&engine, &adopting(LOCAL), &mut |_| {})).unwrap();
        assert_eq!(updated.to.as_deref(), Some("0.0.1-dev.8"), "the version comes from the local image's labels");
        assert_eq!(
            *engine.calls.borrow(),
            [
                "stop nucleo-gateway".to_string(),
                "rename nucleo-gateway nucleo-gateway-previous".into(),
                format!("create nucleo-gateway from {LOCAL}"),
                "start nucleo-gateway".into(),
                "rename socket-proxy socket-proxy-previous".into(),
                format!("create socket-proxy from {PROXY}"),
                "start socket-proxy".into(),
                "remove socket-proxy-previous".into(),
            ],
            "a local image is not pulled, and no state volume is copied"
        );
        let containers = engine.containers.borrow();
        let gateway = &containers["nucleo-gateway"];
        assert!(gateway.running && gateway.settings.contains(&"env SECRET".to_string()), "settings carry over");
        assert_eq!(gateway.labels.get(LABEL_MANAGED).map(String::as_str), Some("true"));
        assert!(!gateway.labels.keys().any(|k| k.starts_with(COMPOSE_LABELS)), "{:?}", gateway.labels);
        let kept = &containers["nucleo-gateway-previous"];
        assert!(!kept.running && kept.labels.contains_key("com.docker.compose.project"), "kept as it was");
        let proxy = &containers["socket-proxy"];
        assert!(proxy.running && proxy.network_of.as_deref() == Some("nucleo-gateway"));
        assert!(!containers.contains_key("socket-proxy-previous"));
    }

    #[test]
    fn will_not_adopt_unasked_or_promise_a_state_copy_it_cannot_take() {
        let engine = Engine::adoptable();
        let err = |o: UpdateOptions| block_on(prepare(&engine, &o)).err().unwrap().to_string();
        assert!(err(options(NEW)).contains("pass --adopt"));
        let err = err(UpdateOptions { adopt: true, ..options(NEW) });
        assert!(err.contains("outside a Docker volume") && err.contains("--no-state-backup"), "{err}");
    }

    #[test]
    fn rolling_back_an_adoption_returns_the_original_container_and_its_network_sharers() {
        let engine = Engine::adoptable();
        block_on(apply_update(&engine, &adopting(LOCAL), &mut |_| {})).unwrap();
        let plan = block_on(prepare_rollback(&engine, None)).unwrap();
        let steps = plan_rollback(&plan).join("\n");
        assert!(steps.contains("Leave the state as it is") && steps.contains("Recreate socket-proxy"), "{steps}");
        block_on(apply_rollback(&engine, &plan, Duration::from_secs(5), &mut |_| {})).unwrap();
        let containers = engine.containers.borrow();
        assert_eq!(containers.len(), 2, "{:?}", containers.keys().collect::<Vec<_>>());
        let gateway = &containers["nucleo-gateway"];
        assert!(gateway.running && gateway.image == OLD && gateway.labels.contains_key("com.docker.compose.project"));
        assert!(containers["socket-proxy"].running);
    }

    #[test]
    fn an_adoption_that_never_gets_healthy_puts_the_original_back_with_its_network_sharers() {
        let engine = Engine::adoptable();
        let err = block_on(apply_update(&engine, &adopting(BROKEN), &mut |_| {})).unwrap_err().to_string();
        assert!(err.starts_with("the update failed and was rolled back"), "{err}");
        let containers = engine.containers.borrow();
        assert_eq!(containers.len(), 2, "{:?}", containers.keys().collect::<Vec<_>>());
        assert!(containers["nucleo-gateway"].running && containers["nucleo-gateway"].image == OLD);
        assert!(containers["socket-proxy"].running);
    }

    #[test]
    fn versions_order_with_dev_builds_before_their_release() {
        assert!(order("0.0.1-dev.10") > order("0.0.1-dev.9"));
        assert!(order("0.0.1") > order("0.0.1-dev.999"));
        assert!(order("v1.2.3") > order("1.2.2"));
        assert_eq!(order("latest"), None);
        assert_eq!(version_of_image("registry:5000/x/nucleo-gateway:1.2.3").as_deref(), Some("1.2.3"));
        assert_eq!(version_of_image("registry:5000/x/nucleo-gateway"), None);
    }
}
