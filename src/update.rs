//! `nucleoctl update` and `nucleoctl rollback`: move an install to another release, and back.
//!
//! One generation is kept for rollback: the old container, stopped and renamed `<name>-previous`, and a copy of
//! the state volume taken while the gateway was stopped, `<volume>-previous`. Every step leaves the install in a
//! state `rollback` can read, so an update that was interrupted partway can still be undone.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};

use crate::install::{LABEL_MANAGED, LABEL_VERSION, cli, wait_healthy};
use crate::runtime::{ContainerDetail, GatewaySpec, OneOff, Runtime, VolumeMount};
use crate::status;

pub const PREVIOUS_SUFFIX: &str = "-previous";
pub const DEFAULT_HEALTH_DEADLINE_SECS: u64 = 900;
/// Written into the backup once the copy finished, so a partial copy is never restored.
const BACKUP_MARKER: &str = ".nucleoctl-backup-complete";
const FROM: &str = "/nucleoctl/from";
const TO: &str = "/nucleoctl/to";
/// The release label every Núcleo image carries.
const IMAGE_VERSION: &str = "org.opencontainers.image.version";

pub struct UpdateOptions {
    pub container: Option<String>,
    pub image: String,
    pub health_deadline: Duration,
    pub auto_rollback: bool,
    pub allow_downgrade: bool,
}

/// An install checked and ready to update.
pub struct Prepared {
    detail: ContainerDetail,
    state: VolumeMount,
    current: Option<String>,
    target: Option<String>,
    keeps_old_generation: bool,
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

fn state_of(detail: &ContainerDetail) -> anyhow::Result<VolumeMount> {
    detail
        .volumes
        .iter()
        .find(|v| v.destination.ends_with("/.openclaw"))
        .cloned()
        .ok_or_else(|| anyhow!("{} has no state volume mounted at a .openclaw directory", detail.name))
}

async fn managed<R: Runtime>(runtime: &R, container: Option<&str>) -> anyhow::Result<ContainerDetail> {
    let name = match container {
        Some(name) => name.to_string(),
        None => status::find_the_gateway(runtime).await?,
    };
    let detail = runtime.container(&name).await?.ok_or_else(|| anyhow!("there is no container named {name}"))?;
    if detail.labels.get(LABEL_MANAGED).map(String::as_str) != Some("true") {
        bail!("{name} was not made by nucleoctl install, so nucleoctl will not change it");
    }
    Ok(detail)
}

/// The settings of the running gateway, with only the image changed.
fn spec_from(detail: &ContainerDetail, state: &VolumeMount, image: &str) -> anyhow::Result<GatewaySpec> {
    let port = detail.port.clone().ok_or_else(|| anyhow!("{} publishes no port", detail.name))?;
    let mut labels: BTreeMap<String, String> = detail
        .labels
        .iter()
        .filter(|(k, _)| k.starts_with("nucleoctl."))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    labels.insert(LABEL_VERSION.into(), env!("CARGO_PKG_VERSION").into());
    Ok(GatewaySpec {
        name: detail.name.clone(),
        image: image.into(),
        command: detail.command.clone(),
        volume: state.clone(),
        listen: port.listen,
        host_port: port.host_port,
        container_port: port.container_port,
        labels,
    })
}

/// Checks an update can start: a healthy install nucleoctl made, and a target that is neither the same release nor
/// an older one unless asked.
pub async fn prepare<R: Runtime>(runtime: &R, options: &UpdateOptions) -> anyhow::Result<Prepared> {
    let detail = managed(runtime, options.container.as_deref()).await?;
    let healthy = detail.state == "running" && matches!(detail.health.as_deref(), None | Some("healthy"));
    if !healthy {
        let health = detail.health.as_deref().map(|h| format!(", {h}")).unwrap_or_default();
        bail!(
            "{} is not running and healthy ({}{health}); see nucleoctl status, and nucleoctl rollback if an update \
             did not finish",
            detail.name,
            detail.state
        );
    }
    let state = state_of(&detail)?;
    let current = detail.image_labels.get(IMAGE_VERSION).cloned();
    let target = version_of_image(&options.image);
    if detail.image == options.image || (current.is_some() && current == target) {
        bail!("{} already runs {}", detail.name, options.image);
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
        || runtime.volume_exists(&previous(&state.name)).await?;
    Ok(Prepared { detail, state, current, target, keeps_old_generation })
}

pub fn plan_update(prepared: &Prepared, options: &UpdateOptions) -> Vec<String> {
    let name = &prepared.detail.name;
    let volume = &prepared.state.name;
    let mut steps = vec![format!(
        "Pull {} (from {} to {})",
        options.image,
        prepared.current.as_deref().unwrap_or("an unknown version"),
        prepared.target.as_deref().unwrap_or("an unknown version")
    )];
    if prepared.keeps_old_generation {
        steps.push(format!(
            "Delete what the last update kept for rollback: {} and {}",
            previous(name),
            previous(volume)
        ));
    }
    steps.extend([
        format!("Stop {name}; the gateway is down from here until the new one is healthy"),
        format!("Copy the state volume {volume} into {} while it is stopped", previous(volume)),
        format!("Keep the old container as {}, stopped, for rollback", previous(name)),
        format!("Create {name} from {} with the same port, volume and settings", options.image),
        format!(
            "Start it, wait up to {} minutes for its health check, then check its version and that it answers",
            options.health_deadline.as_secs().div_ceil(60)
        ),
    ]);
    steps.push(if options.auto_rollback {
        "If it fails, roll back by itself: the old container and the state as it was before the update".into()
    } else {
        "If it fails, leave it for inspection; nucleoctl rollback returns to the old container and state".into()
    });
    steps
}

pub async fn apply_update<R: Runtime>(
    runtime: &R,
    options: &UpdateOptions,
    say: &mut dyn FnMut(&str),
) -> anyhow::Result<Updated> {
    let prepared = prepare(runtime, options).await?;
    let name = prepared.detail.name.clone();
    say(&format!("Pulling {}", options.image));
    runtime.pull(&options.image, &mut |line| say(&format!("  {line}"))).await?;
    if prepared.keeps_old_generation {
        say("Deleting what the last update kept for rollback");
        if runtime.container(&previous(&name)).await?.is_some() {
            runtime.remove_container(&previous(&name)).await?;
        }
        if runtime.volume_exists(&previous(&prepared.state.name)).await? {
            runtime.remove_volume(&previous(&prepared.state.name)).await?;
        }
    }
    // From here the gateway is down, so a failure goes back to the old container.
    match swap(runtime, &prepared, options, say).await {
        Ok(()) => Ok(Updated { from: prepared.current, to: prepared.target }),
        Err(err) if options.auto_rollback => {
            say(&format!("The update failed: {err:#}"));
            say("Rolling back");
            restore(runtime, &name, &prepared.state, options.health_deadline, say)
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

async fn swap<R: Runtime>(
    runtime: &R,
    prepared: &Prepared,
    options: &UpdateOptions,
    say: &mut dyn FnMut(&str),
) -> anyhow::Result<()> {
    let name = &prepared.detail.name;
    let state = &prepared.state;
    let backup = VolumeMount { name: previous(&state.name), destination: TO.into() };
    say(&format!("Stopping {name}"));
    runtime.stop(name).await?;
    say(&format!("Copying {} into {}", state.name, backup.name));
    runtime.create_volume(&backup.name, &BTreeMap::from([("nucleoctl.backup-of".into(), state.name.clone())])).await?;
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
    say(&format!("Keeping the old container as {}", previous(name)));
    runtime.rename(name, &previous(name)).await?;
    say(&format!("Creating and starting {name} from {}", options.image));
    runtime.create_gateway(&spec_from(&prepared.detail, state, &options.image)?).await?;
    runtime.start(name).await?;
    say("Waiting for the health check");
    wait_healthy(runtime, name, options.health_deadline).await?;
    let running = runtime.container(name).await?.ok_or_else(|| anyhow!("{name} disappeared"))?;
    let version = running.image_labels.get(IMAGE_VERSION);
    if prepared.target.is_some() && version != prepared.target.as_ref() {
        bail!("{name} is healthy but reports version {}", version.map(String::as_str).unwrap_or("none"));
    }
    answers(runtime, name).await
}

/// The gateway takes a request, signed in with its own configured token.
async fn answers<R: Runtime>(runtime: &R, name: &str) -> anyhow::Result<()> {
    let call = runtime.exec(name, &cli(&["gateway", "call", "health", "--json"]), &[]).await?;
    if call.code != 0 {
        bail!("{name} is healthy but did not answer a request (exit {}): {}", call.code, call.stdout.trim());
    }
    Ok(())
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
    state: VolumeMount,
}

pub async fn prepare_rollback<R: Runtime>(runtime: &R, container: Option<&str>) -> anyhow::Result<RollbackPlan> {
    let name = rollback_target(runtime, container).await?;
    let Some(previous) = runtime.container(&previous(&name)).await? else {
        bail!("there is no earlier version of {name} kept to roll back to");
    };
    if previous.labels.get(LABEL_MANAGED).map(String::as_str) != Some("true") {
        bail!("{} was not made by nucleoctl, so nucleoctl will not change it", previous.name);
    }
    let state = state_of(&previous)?;
    Ok(RollbackPlan { name, previous, state })
}

pub fn plan_rollback(plan: &RollbackPlan) -> Vec<String> {
    let version = plan.previous.image_labels.get(IMAGE_VERSION).map(String::as_str).unwrap_or("an unknown version");
    vec![
        format!("Remove {}, the container the last update made", plan.name),
        format!(
            "Put the state back as it was before that update, from {}; changes made since are lost",
            previous(&plan.state.name)
        ),
        format!("Rename {} back to {} ({version}) and start it", plan.previous.name, plan.name),
        "Wait for its health check, then check that it answers".into(),
    ]
}

pub async fn apply_rollback<R: Runtime>(
    runtime: &R,
    plan: &RollbackPlan,
    deadline: Duration,
    say: &mut dyn FnMut(&str),
) -> anyhow::Result<()> {
    restore(runtime, &plan.name, &plan.state, deadline, say).await
}

/// Returns `name` to its kept container and state. Safe at any point of an update: what the update had not done
/// yet is simply not undone.
async fn restore<R: Runtime>(
    runtime: &R,
    name: &str,
    state: &VolumeMount,
    deadline: Duration,
    say: &mut dyn FnMut(&str),
) -> anyhow::Result<()> {
    let kept = previous(name);
    let Some(old) = runtime.container(&kept).await? else {
        // The update stopped before it renamed the old container, so the old container still holds the name and
        // the state was only read, never written.
        say(&format!("Starting {name} again"));
        if runtime.container(name).await?.is_some_and(|c| c.state != "running") {
            runtime.start(name).await?;
        }
        wait_healthy(runtime, name, deadline).await?;
        return answers(runtime, name).await;
    };
    if runtime.container(name).await?.is_some() {
        say(&format!("Removing {name}"));
        runtime.remove_container(name).await?;
    }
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
    say(&format!("Renaming {kept} back to {name} and starting it"));
    runtime.rename(&kept, name).await?;
    runtime.start(name).await?;
    wait_healthy(runtime, name, deadline).await?;
    answers(runtime, name).await?;
    if runtime.volume_exists(&backup.name).await? {
        runtime.remove_volume(&backup.name).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::runtime::{Container, PortMapping, RunOutput};

    const OLD: &str = "ghcr.io/example/nucleo-gateway:0.0.1-dev.7";
    const NEW: &str = "ghcr.io/example/nucleo-gateway:0.0.1-dev.8";
    const BROKEN: &str = "ghcr.io/example/nucleo-gateway:0.0.1-dev.9";
    const HOME: &str = "/srv/app/.openclaw";

    #[derive(Clone)]
    struct C {
        image: String,
        running: bool,
        labels: BTreeMap<String, String>,
    }

    /// A small Docker engine: containers and volumes that the operations really change.
    #[derive(Default)]
    struct Engine {
        containers: RefCell<BTreeMap<String, C>>,
        volumes: RefCell<BTreeMap<String, Vec<String>>>,
        calls: RefCell<Vec<String>>,
        fail_copy: bool,
        /// Stops the engine after this call, the way Ctrl-C would.
        interrupt_after: std::cell::Cell<Option<&'static str>>,
    }

    fn managed_labels() -> BTreeMap<String, String> {
        BTreeMap::from([(LABEL_MANAGED.into(), "true".into()), (LABEL_VERSION.into(), "0.0.9".into())])
    }

    impl Engine {
        fn installed() -> Self {
            let engine = Engine::default();
            engine
                .containers
                .borrow_mut()
                .insert("nucleo-gateway".into(), C { image: OLD.into(), running: true, labels: managed_labels() });
            engine.volumes.borrow_mut().insert("nucleo-state".into(), vec!["db@0.0.1-dev.7".into()]);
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
                .map(|(n, c)| Container { name: n.clone(), image: c.image.clone() })
                .collect())
        }
        async fn container(&self, name: &str) -> anyhow::Result<Option<ContainerDetail>> {
            Ok(self.containers.borrow().get(name).map(|c| ContainerDetail {
                name: name.into(),
                image: c.image.clone(),
                state: if c.running { "running" } else { "exited" }.into(),
                health: c.running.then(|| if c.image == BROKEN { "unhealthy" } else { "healthy" }.into()),
                image_labels: BTreeMap::from([(IMAGE_VERSION.into(), version_of_image(&c.image).unwrap())]),
                volumes: vec![VolumeMount { name: "nucleo-state".into(), destination: HOME.into() }],
                labels: c.labels.clone(),
                command: vec!["node".into(), "dist/index.js".into(), "gateway".into()],
                port: Some(PortMapping { listen: "127.0.0.1".into(), host_port: 18789, container_port: 18789 }),
                ..Default::default()
            }))
        }
        async fn volume_sizes(&self) -> anyhow::Result<BTreeMap<String, i64>> {
            Ok(BTreeMap::new())
        }
        async fn pull(&self, image: &str, _: &mut dyn FnMut(&str)) -> anyhow::Result<()> {
            self.log(format!("pull {image}"))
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
        async fn create_gateway(&self, spec: &GatewaySpec) -> anyhow::Result<()> {
            assert_eq!((spec.listen.as_str(), spec.host_port), ("127.0.0.1", 18789), "settings carry over");
            assert_eq!(spec.labels.get(LABEL_MANAGED).map(String::as_str), Some("true"));
            self.containers.borrow_mut().insert(
                spec.name.clone(),
                C { image: spec.image.clone(), running: false, labels: spec.labels.clone() },
            );
            self.log(format!("create {} from {}", spec.name, spec.image))
        }
        async fn start(&self, name: &str) -> anyhow::Result<()> {
            let mut containers = self.containers.borrow_mut();
            let c = containers.get_mut(name).unwrap();
            c.running = true;
            if c.image != BROKEN {
                // Whatever version runs migrates the state to its own format, as a real upgrade does.
                let version = version_of_image(&c.image).unwrap();
                self.volumes.borrow_mut().insert("nucleo-state".into(), vec![format!("db@{version}")]);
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
        async fn exec(&self, _: &str, command: &[String], _: &[String]) -> anyhow::Result<RunOutput> {
            assert!(!command.contains(&"--token".to_string()), "the gateway signs in with its own config");
            Ok(RunOutput::default())
        }
        async fn read_file(&self, _: &str, _: &str) -> anyhow::Result<Vec<u8>> {
            unreachable!()
        }
    }

    fn options(image: &str) -> UpdateOptions {
        UpdateOptions {
            container: None,
            image: image.into(),
            health_deadline: Duration::from_secs(5),
            auto_rollback: true,
            allow_downgrade: false,
        }
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap().block_on(future)
    }

    fn state(engine: &Engine) -> Vec<String> {
        engine.volumes.borrow()["nucleo-state"].clone()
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
                            &VolumeMount { name: "nucleo-state".into(), destination: HOME.into() },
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
        assert!(err(options(NEW)).contains("was not made by nucleoctl install"));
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
