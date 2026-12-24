//! The Docker runtime: talks to the local Docker Engine API over its socket (a named pipe on Windows), the
//! same way the `docker` CLI does, honouring `DOCKER_HOST`.

use std::collections::{BTreeMap, HashMap};
use std::io::Read as _;

use anyhow::{Context, bail};
use bollard::Docker;
use bollard::container::LogOutput;
use bollard::exec::{StartExecOptions, StartExecResults};
use bollard::models::{
    ContainerCreateBody, EndpointSettings, ExecConfig, HealthConfig, HostConfig, NetworkingConfig, PortBinding,
    RestartPolicy, RestartPolicyNameEnum, VolumeCreateRequest,
};
use bollard::query_parameters::{
    BuildImageOptionsBuilder, CreateContainerOptionsBuilder, CreateImageOptionsBuilder, DataUsageOptionsBuilder,
    DownloadFromContainerOptionsBuilder, ListContainersOptionsBuilder, LogsOptionsBuilder,
    RemoveContainerOptionsBuilder, RemoveVolumeOptions, RenameContainerOptionsBuilder, StartContainerOptions,
    StopContainerOptionsBuilder, TagImageOptionsBuilder, UploadToContainerOptionsBuilder, WaitContainerOptions,
};
use futures_util::{StreamExt, TryStreamExt};

use crate::runtime::{
    Container, ContainerDetail, EnvName, GatewaySpec, LocalImage, OneOff, PortMapping, Recreate, RunOutput, Runtime,
    VolumeMount, is_gateway_image, with_env, without,
};

/// Seconds as the Docker API counts health check durations, in nanoseconds.
const SECOND_NS: i64 = 1_000_000_000;

pub struct DockerRuntime {
    docker: Docker,
}

impl DockerRuntime {
    /// Connects and pings the engine, so an unreachable Docker is one clear error before any command runs.
    pub async fn connect() -> anyhow::Result<Self> {
        // A missing socket fails while connecting and a stopped engine fails the ping; both get the same hint.
        let unreachable = || format!("cannot reach Docker at {} (is Docker installed and running?)", docker_host());
        let docker = Docker::connect_with_defaults().with_context(unreachable)?;
        docker.ping().await.with_context(unreachable)?;
        Ok(Self { docker })
    }
}

fn docker_host() -> String {
    std::env::var("DOCKER_HOST").unwrap_or_else(|_| {
        if cfg!(windows) { "npipe:////./pipe/docker_engine".into() } else { "unix:///var/run/docker.sock".into() }
    })
}

impl Runtime for DockerRuntime {
    async fn gateway_containers(&self) -> anyhow::Result<Vec<Container>> {
        let options = ListContainersOptionsBuilder::new().all(true).build();
        let containers = self.docker.list_containers(Some(options)).await?;
        let mut gateways = vec![];
        for c in containers {
            let (Some(image), Some(name)) = (c.image, c.names.and_then(|n| n.into_iter().next())) else { continue };
            let name = name.trim_start_matches('/').to_string();
            if is_gateway_image(&image) && !self.one_off(&name).await? {
                gateways.push(Container { name, image });
            }
        }
        Ok(gateways)
    }

    async fn container(&self, name: &str) -> anyhow::Result<Option<ContainerDetail>> {
        let inspect = match self.docker.inspect_container(name, None).await {
            Ok(inspect) => inspect,
            Err(bollard::errors::Error::DockerResponseServerError { status_code: 404, .. }) => return Ok(None),
            Err(err) => return Err(err).with_context(|| format!("inspecting container {name}")),
        };
        let state = inspect.state.unwrap_or_default();
        let config = inspect.config.unwrap_or_default();
        let image = config.image.clone().unwrap_or_default();
        let port = inspect.host_config.and_then(|h| h.port_bindings).and_then(|ports| {
            ports.into_iter().find_map(|(key, bindings)| {
                let binding = bindings?.into_iter().next()?;
                Some(PortMapping {
                    listen: binding.host_ip.filter(|ip| !ip.is_empty()).unwrap_or_else(|| "0.0.0.0".into()),
                    host_port: binding.host_port?.parse().ok()?,
                    container_port: key.split('/').next()?.parse().ok()?,
                })
            })
        });
        let image_id = inspect.image.unwrap_or_default();
        let image_inspect = self
            .docker
            .inspect_image(&image_id, None::<bollard::query_parameters::InspectImageOptions>)
            .await
            .with_context(|| format!("inspecting image {image_id}"))?;
        // The digest that belongs to the repository the container was created from, when it came from a registry.
        let repo = image.split('@').next().unwrap_or(&image);
        let repo = match repo.rfind(':') {
            Some(i) if !repo[i..].contains('/') => &repo[..i],
            _ => repo,
        };
        let repo_digest =
            image_inspect.repo_digests.unwrap_or_default().into_iter().find(|d| d.split('@').next() == Some(repo));
        let volumes = inspect
            .mounts
            .unwrap_or_default()
            .into_iter()
            .filter(|m| m.typ.as_deref() == Some("volume"))
            .filter_map(|m| Some(VolumeMount { name: m.name?, destination: m.destination? }))
            .collect();
        Ok(Some(ContainerDetail {
            name: inspect.name.unwrap_or_else(|| name.to_string()).trim_start_matches('/').to_string(),
            image,
            repo_digest,
            state: state.status.map(|s| s.to_string()).unwrap_or_else(|| "unknown".into()),
            health: state.health.and_then(|h| h.status).map(|s| s.to_string()).filter(|s| !s.is_empty() && s != "none"),
            started_at: state.started_at.filter(|s| !s.starts_with("0001-")),
            image_labels: image_inspect.config.and_then(|c| c.labels).unwrap_or_default().into_iter().collect(),
            volumes,
            labels: config.labels.unwrap_or_default().into_iter().collect(),
            command: config.cmd.unwrap_or_default(),
            port,
            stop_timeout_s: config.stop_timeout,
        }))
    }

    async fn volume_sizes(&self) -> anyhow::Result<BTreeMap<String, i64>> {
        // No `type` filter: bollard cannot URL-encode its list value, and the request fails before it is sent.
        let options = DataUsageOptionsBuilder::new().verbose(true).build();
        let usage = self.docker.df(Some(options)).await.context("reading Docker's disk usage")?;
        let items = usage.volume_usage.and_then(|v| v.items).unwrap_or_default();
        Ok(items
            .into_iter()
            .filter_map(|item| {
                let name = item.get("Name")?.as_str()?.to_string();
                let size = item.get("UsageData")?.get("Size")?.as_i64()?;
                Some((name, size))
            })
            .collect())
    }

    async fn pull(&self, image: &str, progress: &mut dyn FnMut(&str)) -> anyhow::Result<()> {
        let options = CreateImageOptionsBuilder::new().from_image(image).build();
        let mut stream = self.docker.create_image(Some(options), None, None);
        while let Some(info) = stream.next().await {
            let info = info.with_context(|| format!("pulling {image}"))?;
            if let Some(err) = info.error_detail.and_then(|e| e.message) {
                bail!("pulling {image}: {err}");
            }
            // Per-layer lines carry a layer id; a person needs only the ones about the image as a whole.
            if let (Some(status), None) = (info.status, info.id) {
                progress(&status);
            }
        }
        Ok(())
    }

    async fn build(
        &self,
        context: Vec<u8>,
        args: &BTreeMap<String, String>,
        progress: &mut dyn FnMut(&str),
    ) -> anyhow::Result<String> {
        let args: HashMap<String, String> = args.clone().into_iter().collect();
        // The classic builder: its result is an image in this engine, which is what the update runs.
        let options =
            BuildImageOptionsBuilder::new().dockerfile("Dockerfile").rm(true).forcerm(true).buildargs(&args).build();
        let mut stream = self.docker.build_image(options, None, Some(bollard::body_full(context.into())));
        let mut id = None;
        while let Some(info) = stream.next().await {
            let info = info.context("building the image")?;
            if let Some(err) = info.error_detail.and_then(|e| e.message) {
                bail!("{err}");
            }
            if let Some(image) = info.aux {
                id = image.id.or(id);
            }
            // The build's own output is long; a person needs the steps, which say what it is doing.
            for line in info.stream.as_deref().unwrap_or_default().lines() {
                if line.starts_with("Step ") {
                    progress(line.trim());
                }
            }
        }
        id.context("the build finished without naming the image it made")
    }

    async fn tag(&self, image: &str, reference: &str) -> anyhow::Result<()> {
        let (repo, tag) = reference.rsplit_once(':').filter(|(_, t)| !t.contains('/')).unwrap_or((reference, "latest"));
        let options = TagImageOptionsBuilder::new().repo(repo).tag(tag).build();
        self.docker.tag_image(image, Some(options)).await.with_context(|| format!("tagging {image} as {reference}"))
    }

    async fn logs_tail(&self, name: &str, lines: usize) -> anyhow::Result<String> {
        let options = LogsOptionsBuilder::new().stdout(true).stderr(true).tail(&lines.to_string()).build();
        let logs: Vec<LogOutput> = self
            .docker
            .logs(name, Some(options))
            .try_collect()
            .await
            .with_context(|| format!("reading {name}'s log"))?;
        Ok(logs.iter().map(|l| l.to_string()).collect())
    }

    async fn volume_exists(&self, name: &str) -> anyhow::Result<bool> {
        match self.docker.inspect_volume(name).await {
            Ok(_) => Ok(true),
            Err(bollard::errors::Error::DockerResponseServerError { status_code: 404, .. }) => Ok(false),
            Err(err) => Err(err).with_context(|| format!("inspecting volume {name}")),
        }
    }

    async fn create_volume(&self, name: &str, labels: &BTreeMap<String, String>) -> anyhow::Result<()> {
        let request = VolumeCreateRequest {
            name: Some(name.to_string()),
            labels: Some(labels.clone().into_iter().collect()),
            ..Default::default()
        };
        self.docker.create_volume(request).await.with_context(|| format!("creating volume {name}"))?;
        Ok(())
    }

    async fn remove_volume(&self, name: &str) -> anyhow::Result<()> {
        self.docker
            .remove_volume(name, None::<RemoveVolumeOptions>)
            .await
            .with_context(|| format!("removing volume {name}"))
    }

    async fn run_once(&self, spec: &OneOff) -> anyhow::Result<RunOutput> {
        let body = ContainerCreateBody {
            image: Some(spec.image.clone()),
            user: spec.user.clone(),
            entrypoint: Some(spec.command.clone()),
            cmd: Some(vec![]),
            host_config: Some(HostConfig {
                binds: Some(spec.volumes.iter().map(|v| format!("{}:{}", v.name, v.destination)).collect()),
                cap_drop: Some(vec!["NET_RAW".into(), "NET_ADMIN".into()]),
                security_opt: Some(vec!["no-new-privileges:true".into()]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let id = self.docker.create_container(None, body).await.context("creating a one-off container")?.id;
        let result = async {
            if !spec.files.is_empty() {
                let options = UploadToContainerOptionsBuilder::new().path("/").build();
                self.docker
                    .upload_to_container(&id, Some(options), bollard::body_full(tar_of(&spec.files)?.into()))
                    .await?;
            }
            self.docker.start_container(&id, None::<StartContainerOptions>).await?;
            let mut code = 0;
            let mut wait = self.docker.wait_container(&id, None::<WaitContainerOptions>);
            while let Some(r) = wait.next().await {
                match r {
                    Ok(r) => code = r.status_code,
                    // A non-zero exit arrives as this error, carrying the code.
                    Err(bollard::errors::Error::DockerContainerWaitError { code: c, .. }) => code = c,
                    Err(err) => return Err(anyhow::Error::from(err)),
                }
            }
            let options = LogsOptionsBuilder::new().stdout(true).stderr(true).build();
            let logs: Vec<LogOutput> = self.docker.logs(&id, Some(options)).try_collect().await?;
            Ok(collect(code, logs))
        }
        .await;
        let _ = self.remove_container(&id).await;
        result.with_context(|| format!("running {}", spec.command.join(" ")))
    }

    async fn create_gateway(&self, spec: &GatewaySpec) -> anyhow::Result<()> {
        let port = format!("{}/tcp", spec.container_port);
        let body = ContainerCreateBody {
            image: Some(spec.image.clone()),
            cmd: Some(spec.command.clone()),
            labels: Some(spec.labels.clone().into_iter().collect()),
            exposed_ports: Some(vec![port.clone()]),
            // The runtime's deadline, and the same deadline told to the gateway, which cannot read it from inside.
            stop_timeout: Some(spec.stop_timeout_s),
            env: Some(vec![format!("{}={}", crate::update::STOP_TIMEOUT_ENV, spec.stop_timeout_s * 1000)]),
            // Upstream's compose health check: the image's own waits three minutes before its first check.
            healthcheck: Some(HealthConfig {
                test: Some(vec!["CMD".into(), "node".into(), "dist/docker-healthcheck.js".into()]),
                interval: Some(30 * SECOND_NS),
                timeout: Some(5 * SECOND_NS),
                retries: Some(5),
                start_period: Some(20 * SECOND_NS),
                ..Default::default()
            }),
            host_config: Some(HostConfig {
                binds: Some(vec![format!("{}:{}", spec.volume.name, spec.volume.destination)]),
                port_bindings: Some(HashMap::from([(
                    port,
                    Some(vec![PortBinding {
                        host_ip: Some(spec.listen.clone()),
                        host_port: Some(spec.host_port.to_string()),
                    }]),
                )])),
                restart_policy: Some(RestartPolicy {
                    name: Some(RestartPolicyNameEnum::UNLESS_STOPPED),
                    ..Default::default()
                }),
                init: Some(true),
                cap_drop: Some(vec!["NET_RAW".into(), "NET_ADMIN".into()]),
                security_opt: Some(vec!["no-new-privileges:true".into()]),
                // Lets the gateway reach model servers on the host, as upstream's compose file does.
                extra_hosts: Some(vec!["host.docker.internal:host-gateway".into()]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let options = CreateContainerOptionsBuilder::new().name(&spec.name).build();
        self.docker
            .create_container(Some(options), body)
            .await
            .with_context(|| format!("creating container {}", spec.name))?;
        Ok(())
    }

    async fn start(&self, name: &str) -> anyhow::Result<()> {
        self.docker
            .start_container(name, None::<StartContainerOptions>)
            .await
            .with_context(|| format!("starting {name}"))?;
        Ok(())
    }

    async fn stop(&self, name: &str) -> anyhow::Result<()> {
        // The gateway's own shutdown flushes its state: give it the grace its container asks for, or a minute.
        let grace = match self.docker.inspect_container(name, None).await {
            Ok(inspect) => inspect.config.and_then(|c| c.stop_timeout).unwrap_or(60),
            Err(_) => 60,
        };
        let options = StopContainerOptionsBuilder::new().t(grace.try_into().unwrap_or(60)).build();
        self.docker.stop_container(name, Some(options)).await.with_context(|| format!("stopping {name}"))?;
        Ok(())
    }

    async fn rename(&self, name: &str, new_name: &str) -> anyhow::Result<()> {
        let options = RenameContainerOptionsBuilder::new().name(new_name).build();
        self.docker.rename_container(name, options).await.with_context(|| format!("renaming {name} to {new_name}"))
    }

    async fn remove_container(&self, name: &str) -> anyhow::Result<()> {
        let options = RemoveContainerOptionsBuilder::new().force(true).build();
        self.docker.remove_container(name, Some(options)).await.with_context(|| format!("removing container {name}"))
    }

    async fn exec(&self, name: &str, command: &[String], env: &[String]) -> anyhow::Result<RunOutput> {
        let config = ExecConfig {
            cmd: Some(command.to_vec()),
            env: Some(env.to_vec()),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            ..Default::default()
        };
        let exec = self.docker.create_exec(name, config).await.with_context(|| format!("exec in {name}"))?;
        let mut logs = Vec::new();
        if let StartExecResults::Attached { mut output, .. } =
            self.docker.start_exec(&exec.id, None::<StartExecOptions>).await?
        {
            while let Some(chunk) = output.next().await {
                logs.push(chunk?);
            }
        }
        let code = self.docker.inspect_exec(&exec.id).await?.exit_code.unwrap_or(-1);
        Ok(collect(code, logs))
    }

    async fn exec_input(&self, name: &str, command: &[String], input: &[u8]) -> anyhow::Result<RunOutput> {
        use tokio::io::AsyncWriteExt as _;
        let config = ExecConfig {
            cmd: Some(command.to_vec()),
            attach_stdin: Some(true),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            ..Default::default()
        };
        let exec = self.docker.create_exec(name, config).await.with_context(|| format!("exec in {name}"))?;
        let mut logs = Vec::new();
        if let StartExecResults::Attached { mut output, input: mut stdin } =
            self.docker.start_exec(&exec.id, None::<StartExecOptions>).await?
        {
            stdin.write_all(input).await.context("writing to the command's standard input")?;
            stdin.shutdown().await.context("closing the command's standard input")?;
            drop(stdin);
            while let Some(chunk) = output.next().await {
                logs.push(chunk?);
            }
        }
        let code = self.docker.inspect_exec(&exec.id).await?.exit_code.unwrap_or(-1);
        Ok(collect(code, logs))
    }

    async fn definition(&self, name: &str) -> anyhow::Result<crate::spec::Service> {
        use crate::spec::{Health, PortEntry, Service, VolumeEntry, VolumeKind};
        let c = self.docker.inspect_container(name, None).await.with_context(|| format!("inspecting {name}"))?;
        let config = c.config.unwrap_or_default();
        let image = self
            .docker
            .inspect_image(
                c.image.as_deref().unwrap_or_default(),
                None::<bollard::query_parameters::InspectImageOptions>,
            )
            .await
            .with_context(|| format!("inspecting the image of {name}"))?
            .config
            .unwrap_or_default();
        let host = c.host_config.unwrap_or_default();
        let id = c.id.unwrap_or_default();
        // What the image supplies is the image's to supply, the way an update treats it.
        let own = |value: Option<Vec<String>>, image: &Option<Vec<String>>| value.filter(|v| Some(v) != image.as_ref());
        let inherited = image.env.clone().unwrap_or_default();
        let environment = config
            .env
            .unwrap_or_default()
            .iter()
            .filter(|e| !inherited.contains(e))
            .map(|e| e.split_once('=').map_or(e.as_str(), |(n, _)| n).to_string())
            // nucleoctl sets this itself from the stop timeout, so a file never needs to.
            .filter(|n| n != crate::update::STOP_TIMEOUT_ENV)
            .collect();
        let image_labels = image.labels.clone().unwrap_or_default();
        let labels = config
            .labels
            .unwrap_or_default()
            .into_iter()
            .filter(|(k, v)| {
                image_labels.get(k) != Some(v) && !k.starts_with("com.docker.compose.") && !k.starts_with("nucleoctl.")
            })
            .collect();
        let mut volumes = vec![];
        let mut unexpressed = vec![];
        for m in c.mounts.unwrap_or_default() {
            let kind = m.typ.map(|t| t.to_string()).unwrap_or_default();
            let target = m.destination.unwrap_or_default();
            let read_only = m.rw == Some(false);
            match kind.as_str() {
                "volume" => {
                    let source = m.name.unwrap_or_default();
                    // An anonymous volume an image declared is the image's; it is made again from the image.
                    if source.len() == 64 && source.bytes().all(|b| b.is_ascii_hexdigit()) {
                        continue;
                    }
                    volumes.push(VolumeEntry { kind: VolumeKind::Volume, source, target, read_only });
                }
                "bind" => volumes.push(VolumeEntry {
                    kind: VolumeKind::Bind,
                    source: m.source.unwrap_or_default(),
                    target,
                    read_only,
                }),
                "tmpfs" => {
                    volumes.push(VolumeEntry { kind: VolumeKind::Tmpfs, source: String::new(), target, read_only })
                }
                other => unexpressed.push(format!("a {other} mount at {target}")),
            }
        }
        for (path, _) in host.tmpfs.clone().unwrap_or_default() {
            if !volumes.iter().any(|v| v.target == path) {
                volumes.push(VolumeEntry {
                    kind: VolumeKind::Tmpfs,
                    source: String::new(),
                    target: path,
                    read_only: false,
                });
            }
        }
        let mut ports = vec![];
        for (key, bindings) in host.port_bindings.clone().unwrap_or_default() {
            let (target, protocol) = key.split_once('/').unwrap_or((&key, "tcp"));
            let Ok(target) = target.parse::<u16>() else { continue };
            for b in bindings.unwrap_or_default() {
                ports.push(PortEntry {
                    host_ip: b.host_ip.filter(|ip| !ip.is_empty() && ip != "0.0.0.0" && ip != "::"),
                    published: b.host_port.and_then(|p| p.parse().ok()),
                    target,
                    protocol: protocol.to_string(),
                });
            }
        }
        ports.sort_by_key(|p| (p.target, p.published));
        let mode = host.network_mode.clone().unwrap_or_default();
        let mut networks = BTreeMap::new();
        let mut network_mode = None;
        if matches!(mode.as_str(), "host" | "none") {
            network_mode = Some(mode.clone());
        } else if !mode.starts_with("container:") {
            for (net, endpoint) in c.network_settings.and_then(|n| n.networks).unwrap_or_default() {
                if net == "bridge" && matches!(mode.as_str(), "default" | "bridge" | "") {
                    continue;
                }
                let aliases: Vec<String> = endpoint
                    .aliases
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|a| !id.starts_with(a.as_str()) && a != name)
                    .collect();
                networks.insert(net, aliases);
            }
        }
        let seconds = |ns: Option<i64>| ns.filter(|n| *n > 0).map(|n| n / 1_000_000_000);
        let healthcheck = config.healthcheck.filter(|h| Some(h) != image.healthcheck.as_ref()).and_then(|h| {
            let test = h.test.filter(|t| !t.is_empty())?;
            Some(Health {
                test,
                interval_seconds: seconds(h.interval),
                timeout_seconds: seconds(h.timeout),
                retries: h.retries.filter(|r| *r > 0),
                start_period_seconds: seconds(h.start_period),
                start_interval_seconds: seconds(h.start_interval),
            })
        });
        let restart = host.restart_policy.clone().and_then(|p| {
            let name = p.name.map(|n| n.to_string()).unwrap_or_default();
            match name.as_str() {
                "" | "no" => None,
                "on-failure" => Some(match p.maximum_retry_count.filter(|n| *n > 0) {
                    Some(n) => format!("on-failure:{n}"),
                    None => "on-failure".into(),
                }),
                other => Some(other.to_string()),
            }
        });
        let mut also = |cond: bool, what: &str| {
            if cond {
                unexpressed.push(what.to_string());
            }
        };
        also(host.ulimits.as_ref().is_some_and(|v| !v.is_empty()), "ulimits");
        // Everything else a container can carry that this format does not write, so none of it is dropped unnamed.
        also(host.cpu_quota.is_some_and(|n| n > 0) || host.cpu_period.is_some_and(|n| n > 0), "cpu_quota/cpu_period");
        also(host.cpuset_cpus.as_deref().is_some_and(|c| !c.is_empty()), "cpuset");
        also(host.cpuset_mems.as_deref().is_some_and(|c| !c.is_empty()), "cpuset_mems");
        also(host.memory_swap.is_some_and(|n| n != 0 && Some(n) != host.memory.map(|m| m * 2)), "memswap_limit");
        also(host.memory_swappiness.is_some_and(|n| n >= 0), "mem_swappiness");
        also(host.oom_kill_disable == Some(true), "oom_kill_disable");
        also(host.oom_score_adj.is_some_and(|n| n != 0), "oom_score_adj");
        also(host.blkio_weight_device.as_ref().is_some_and(|v| !v.is_empty()), "blkio weight_device");
        also(
            host.blkio_device_read_bps.as_ref().is_some_and(|v| !v.is_empty())
                || host.blkio_device_write_bps.as_ref().is_some_and(|v| !v.is_empty())
                || host.blkio_device_read_iops.as_ref().is_some_and(|v| !v.is_empty())
                || host.blkio_device_write_iops.as_ref().is_some_and(|v| !v.is_empty()),
            "blkio device limits",
        );
        also(host.cgroup_parent.as_deref().is_some_and(|c| !c.is_empty()), "cgroup_parent");
        also(host.ipc_mode.as_deref().is_some_and(|m| !m.is_empty() && m != "private" && m != "shareable"), "ipc");
        also(host.uts_mode.as_deref().is_some_and(|m| !m.is_empty()), "uts");
        also(host.dns_options.as_ref().is_some_and(|v| !v.is_empty()), "dns_opt");
        also(host.volumes_from.as_ref().is_some_and(|v| !v.is_empty()), "volumes_from");
        also(host.links.as_ref().is_some_and(|v| !v.is_empty()), "links");
        also(host.storage_opt.as_ref().is_some_and(|v| !v.is_empty()), "storage_opt");
        also(host.sysctls.as_ref().is_some_and(|v| !v.is_empty()), "sysctls");
        also(host.dns.as_ref().is_some_and(|v| !v.is_empty()), "dns");
        also(host.dns_search.as_ref().is_some_and(|v| !v.is_empty()), "dns_search");
        also(host.group_add.as_ref().is_some_and(|v| !v.is_empty()), "group_add");
        also(host.pid_mode.as_deref().is_some_and(|m| !m.is_empty()), "pid");
        also(host.userns_mode.as_deref().is_some_and(|m| !m.is_empty()), "userns_mode");
        also(host.readonly_rootfs == Some(true), "read_only");
        also(host.pids_limit.is_some_and(|n| n > 0), "pids_limit");
        also(host.device_requests.as_ref().is_some_and(|v| !v.is_empty()), "device requests (GPUs)");
        also(host.runtime.as_deref().is_some_and(|r| !r.is_empty() && r != "runc"), "runtime");
        also(
            host.log_config.as_ref().is_some_and(|l| {
                l.typ.as_deref().is_some_and(|t| t != "json-file") || l.config.as_ref().is_some_and(|c| !c.is_empty())
            }),
            "logging",
        );
        let hostname = config.hostname.filter(|h| !id.starts_with(h.as_str()) && !mode.starts_with("container:"));
        Ok(Service {
            name: name.to_string(),
            image: config.image.unwrap_or_default(),
            entrypoint: own(config.entrypoint, &image.entrypoint),
            command: own(config.cmd, &image.cmd),
            environment,
            volumes,
            ports,
            networks,
            shares_gateway_network: false,
            network_mode,
            healthcheck,
            restart,
            labels,
            hostname,
            user: config.user.filter(|u| !u.is_empty() && Some(u) != image.user.as_ref()),
            working_dir: config.working_dir.filter(|w| !w.is_empty() && Some(w) != image.working_dir.as_ref()),
            stop_signal: config.stop_signal.filter(|s| Some(s) != image.stop_signal.as_ref()),
            stop_grace_seconds: config.stop_timeout,
            memory_limit: host.memory.filter(|n| *n > 0),
            memory_reservation: host.memory_reservation.filter(|n| *n > 0),
            cpus: host.nano_cpus.filter(|n| *n > 0).map(|n| n as f64 / 1e9),
            cpu_shares: host.cpu_shares.filter(|n| *n > 0 && *n != 1024),
            blkio_weight: host.blkio_weight.filter(|w| *w > 0),
            extra_hosts: host.extra_hosts.clone().unwrap_or_default(),
            cap_add: host.cap_add.clone().unwrap_or_default(),
            cap_drop: host.cap_drop.clone().unwrap_or_default(),
            privileged: host.privileged == Some(true),
            init: host.init,
            shm_size: host.shm_size.filter(|n| *n > 0 && *n != 64 * 1024 * 1024),
            devices: host
                .devices
                .clone()
                .unwrap_or_default()
                .into_iter()
                .map(|d| {
                    format!(
                        "{}:{}:{}",
                        d.path_on_host.unwrap_or_default(),
                        d.path_in_container.unwrap_or_default(),
                        d.cgroup_permissions.unwrap_or_else(|| "rwm".into())
                    )
                })
                .collect(),
            security_opt: host.security_opt.clone().unwrap_or_default(),
            unexpressed,
        })
    }

    async fn env_names(&self, name: &str) -> anyhow::Result<Vec<EnvName>> {
        let container =
            self.docker.inspect_container(name, None).await.with_context(|| format!("inspecting {name}"))?;
        let config = container.config.unwrap_or_default();
        let image = self
            .docker
            .inspect_image(
                config.image.as_deref().unwrap_or_default(),
                None::<bollard::query_parameters::InspectImageOptions>,
            )
            .await
            .with_context(|| format!("inspecting the image of {name}"))?;
        let inherited = image.config.and_then(|c| c.env).unwrap_or_default();
        // Only names leave this function; values stay in Docker.
        Ok(config
            .env
            .unwrap_or_default()
            .iter()
            .map(|e| EnvName {
                name: e.split_once('=').map_or(e.as_str(), |(n, _)| n).to_string(),
                from_image: inherited.contains(e),
            })
            .collect())
    }

    async fn env_matching(&self, name: &str, values: &BTreeMap<String, String>) -> anyhow::Result<Vec<String>> {
        let container =
            self.docker.inspect_container(name, None).await.with_context(|| format!("inspecting {name}"))?;
        let env = container.config.and_then(|c| c.env).unwrap_or_default();
        // Only names leave this function; values stay in Docker.
        Ok(values.iter().filter(|(n, v)| env.contains(&format!("{n}={v}"))).map(|(n, _)| n.clone()).collect())
    }

    async fn read_file(&self, name: &str, path: &str) -> anyhow::Result<Vec<u8>> {
        let options = DownloadFromContainerOptionsBuilder::new().path(path).build();
        let chunks: Vec<bytes::Bytes> = self
            .docker
            .download_from_container(name, Some(options))
            .try_collect()
            .await
            .with_context(|| format!("reading {path} from {name}"))?;
        // The API answers with a tar archive holding the one file.
        let archive: Vec<u8> = chunks.concat();
        let mut tar = tar::Archive::new(archive.as_slice());
        let mut entry = tar.entries()?.next().context("the archive Docker returned is empty")??;
        let mut content = Vec::new();
        entry.read_to_end(&mut content)?;
        Ok(content)
    }

    async fn local_image(&self, image: &str) -> anyhow::Result<Option<LocalImage>> {
        match self.docker.inspect_image(image, None::<bollard::query_parameters::InspectImageOptions>).await {
            Ok(inspect) => Ok(Some(LocalImage {
                labels: inspect.config.and_then(|c| c.labels).unwrap_or_default().into_iter().collect(),
                from_registry: !inspect.repo_digests.unwrap_or_default().is_empty(),
            })),
            Err(bollard::errors::Error::DockerResponseServerError { status_code: 404, .. }) => Ok(None),
            Err(err) => Err(err).with_context(|| format!("inspecting image {image}")),
        }
    }

    async fn recreate(&self, from: &str, name: &str, change: &Recreate) -> anyhow::Result<()> {
        let old = self.docker.inspect_container(from, None).await.with_context(|| format!("inspecting {from}"))?;
        let config = old.config.unwrap_or_default();
        let old_image = self
            .docker
            .inspect_image(
                old.image.as_deref().unwrap_or_default(),
                None::<bollard::query_parameters::InspectImageOptions>,
            )
            .await
            .with_context(|| format!("inspecting the image of {from}"))?
            .config
            .unwrap_or_default();
        let image = change.image.clone().or(config.image.clone());
        let mut host_config = old.host_config.unwrap_or_default();
        let mut networking_config = None;
        let mut hostname = config.hostname.clone();
        if let Some(target) = &change.network_of {
            host_config.network_mode = Some(format!("container:{target}"));
            // A container in another's network namespace takes that container's hostname.
            hostname = None;
        } else {
            // Docker names a container's host after its id unless told otherwise; that name is not a setting.
            let id = old.id.unwrap_or_default();
            if hostname.as_deref().is_some_and(|h| id.starts_with(h)) {
                hostname = None;
            }
            let networks = old.network_settings.and_then(|n| n.networks).unwrap_or_default();
            let mode = host_config.network_mode.as_deref().unwrap_or("default");
            if !matches!(mode, "default" | "bridge" | "host" | "none") && !mode.starts_with("container:") {
                let endpoints = networks
                    .into_iter()
                    .map(|(network, endpoint)| {
                        // Only what was asked for carries over; addresses and ids belong to the old endpoint.
                        let aliases = endpoint.aliases.map(|a| a.into_iter().filter(|a| !id.starts_with(a)).collect());
                        let settings = EndpointSettings {
                            aliases,
                            ipam_config: endpoint.ipam_config,
                            links: endpoint.links,
                            driver_opts: endpoint.driver_opts,
                            ..Default::default()
                        };
                        (network, settings)
                    })
                    .collect();
                networking_config = Some(NetworkingConfig { endpoints_config: Some(endpoints) });
            }
        }
        // What the old image supplied is the new image's to supply.
        let own = |value: Option<Vec<String>>, image: &Option<Vec<String>>| value.filter(|v| Some(v) != image.as_ref());
        let inherited = old_image.env.clone().unwrap_or_default();
        let env: Vec<String> = config.env.unwrap_or_default().into_iter().filter(|e| !inherited.contains(e)).collect();
        let env = Some(without(with_env(env, &change.env), &change.unset));
        let image_labels = old_image.labels.clone().unwrap_or_default();
        let mut labels: BTreeMap<String, String> = config
            .labels
            .unwrap_or_default()
            .into_iter()
            .filter(|(k, v)| image_labels.get(k) != Some(v))
            .filter(|(k, _)| !change.drop_label_prefixes.iter().any(|p| k.starts_with(p)))
            .collect();
        if let Some(d) = &change.desired {
            // The file's labels replace the container's own; nucleoctl's are set over them all the same.
            labels = d
                .labels
                .clone()
                .into_iter()
                .filter(|(k, _)| !change.drop_label_prefixes.iter().any(|p| k.starts_with(p)))
                .collect();
        }
        labels.extend(change.labels.clone());
        let mut body = ContainerCreateBody {
            image,
            hostname,
            domainname: config.domainname,
            user: config.user.filter(|u| Some(u) != old_image.user.as_ref()),
            env,
            cmd: own(config.cmd, &old_image.cmd),
            entrypoint: own(config.entrypoint, &old_image.entrypoint),
            working_dir: config.working_dir.filter(|w| Some(w) != old_image.working_dir.as_ref()),
            exposed_ports: own(config.exposed_ports, &old_image.exposed_ports),
            volumes: own(config.volumes, &old_image.volumes),
            healthcheck: config.healthcheck.filter(|h| Some(h) != old_image.healthcheck.as_ref()),
            stop_signal: config.stop_signal.filter(|s| Some(s) != old_image.stop_signal.as_ref()),
            stop_timeout: change.stop_timeout_s.or(config.stop_timeout),
            tty: config.tty,
            open_stdin: config.open_stdin,
            labels: Some(labels.into_iter().collect()),
            host_config: Some(host_config),
            networking_config,
            ..Default::default()
        };
        if let Some(d) = &change.desired {
            apply_definition(d, &mut body, change.network_of.is_some());
            if let Some(image) = &change.image {
                body.image = Some(image.clone());
            }
            if let Some(stop) = change.stop_timeout_s {
                body.stop_timeout = Some(stop);
            }
        }
        let options = CreateContainerOptionsBuilder::new().name(name).build();
        self.docker
            .create_container(Some(options), body)
            .await
            .with_context(|| format!("creating container {name} from the settings of {from}"))?;
        Ok(())
    }

    async fn create_from(
        &self,
        service: &crate::spec::Service,
        network_of: Option<&str>,
        env: &BTreeMap<String, String>,
    ) -> anyhow::Result<()> {
        let mut body = ContainerCreateBody {
            env: Some(env.iter().map(|(name, value)| format!("{name}={value}")).collect()),
            labels: Some(service.labels.clone().into_iter().collect()),
            host_config: Some(HostConfig::default()),
            ..Default::default()
        };
        apply_definition(service, &mut body, network_of.is_some());
        if let Some(target) = network_of {
            body.host_config.get_or_insert_with(Default::default).network_mode = Some(format!("container:{target}"));
        }
        let options = CreateContainerOptionsBuilder::new().name(&service.name).build();
        self.docker
            .create_container(Some(options), body)
            .await
            .with_context(|| format!("creating container {} from its definition", service.name))?;
        Ok(())
    }

    async fn sharing_network_of(&self, name: &str) -> anyhow::Result<Vec<String>> {
        let id = match self.docker.inspect_container(name, None).await {
            Ok(inspect) => inspect.id.unwrap_or_default(),
            Err(bollard::errors::Error::DockerResponseServerError { status_code: 404, .. }) => return Ok(vec![]),
            Err(err) => return Err(err).with_context(|| format!("inspecting container {name}")),
        };
        let options = ListContainersOptionsBuilder::new().all(true).build();
        let containers = self.docker.list_containers(Some(options)).await?;
        let mut sharing = vec![];
        for c in containers {
            let mode = c.host_config.as_ref().and_then(|h| h.network_mode.as_deref()).unwrap_or_default();
            if mode != format!("container:{id}") && mode != format!("container:{name}") {
                continue;
            }
            let Some(sharer) = c.names.and_then(|n| n.into_iter().next()) else { continue };
            let sharer = sharer.trim_start_matches('/').to_string();
            if !self.one_off(&sharer).await? {
                sharing.push(sharer);
            }
        }
        Ok(sharing)
    }
}

impl DockerRuntime {
    /// A container started to run once and be removed (`docker run --rm`), such as a command run with the gateway's
    /// image or in its network. It is neither a second gateway nor a sidecar to recreate: recreating it would run its
    /// command again, and it goes away by itself. One that vanished while being looked at counts as one-off.
    async fn one_off(&self, name: &str) -> anyhow::Result<bool> {
        match self.docker.inspect_container(name, None).await {
            Ok(inspect) => Ok(inspect.host_config.and_then(|h| h.auto_remove).unwrap_or(false)),
            Err(bollard::errors::Error::DockerResponseServerError { status_code: 404, .. }) => Ok(true),
            Err(err) => Err(err).with_context(|| format!("inspecting container {name}")),
        }
    }
}

/// A tar archive of the files, readable by any user: the container that reads them is removed right after.
fn tar_of(files: &[(String, Vec<u8>)]) -> anyhow::Result<Vec<u8>> {
    let mut archive = tar::Builder::new(Vec::new());
    for (path, content) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        archive.append_data(&mut header, path.trim_start_matches('/'), content.as_slice())?;
    }
    Ok(archive.into_inner()?)
}

fn collect(code: i64, logs: Vec<LogOutput>) -> RunOutput {
    let mut out = RunOutput { code, ..Default::default() };
    for log in logs {
        match log {
            LogOutput::StdErr { message } => out.stderr.push_str(&String::from_utf8_lossy(&message)),
            other => out.stdout.push_str(&String::from_utf8_lossy(&other.into_bytes())),
        }
    }
    out
}

/// The restart policy a Compose restart value names.
fn restart_policy(restart: Option<&str>) -> RestartPolicy {
    let (name, count) = match restart.unwrap_or("no") {
        "always" => (RestartPolicyNameEnum::ALWAYS, None),
        "unless-stopped" => (RestartPolicyNameEnum::UNLESS_STOPPED, None),
        "on-failure" => (RestartPolicyNameEnum::ON_FAILURE, None),
        other => match other.strip_prefix("on-failure:").and_then(|n| n.parse().ok()) {
            Some(n) => (RestartPolicyNameEnum::ON_FAILURE, Some(n)),
            None => (RestartPolicyNameEnum::NO, None),
        },
    };
    RestartPolicy { name: Some(name), maximum_retry_count: count }
}

/// Writes a definition from a Compose file over a container's settings: every setting the format carries comes from
/// the file, and the rest stay as they were. The image and the stop timeout are the caller's to settle after.
fn apply_definition(d: &crate::spec::Service, body: &mut ContainerCreateBody, joins_another: bool) {
    use crate::spec::VolumeKind;
    use bollard::models::{DeviceMapping, Mount, MountType};
    let ns = |s: Option<i64>| s.map(|s| s * 1_000_000_000);
    body.image = Some(d.image.clone());
    body.entrypoint = d.entrypoint.clone();
    body.cmd = d.command.clone();
    body.user = d.user.clone();
    body.working_dir = d.working_dir.clone();
    body.stop_signal = d.stop_signal.clone();
    if d.stop_grace_seconds.is_some() {
        body.stop_timeout = d.stop_grace_seconds;
    }
    if !joins_another {
        body.hostname = d.hostname.clone();
    }
    body.healthcheck = d.healthcheck.as_ref().map(|h| HealthConfig {
        test: Some(h.test.clone()),
        interval: ns(h.interval_seconds),
        timeout: ns(h.timeout_seconds),
        retries: h.retries,
        start_period: ns(h.start_period_seconds),
        start_interval: ns(h.start_interval_seconds),
    });
    let mut bindings: HashMap<String, Option<Vec<PortBinding>>> = HashMap::new();
    for p in &d.ports {
        let binding = PortBinding { host_ip: p.host_ip.clone(), host_port: p.published.map(|n| n.to_string()) };
        bindings
            .entry(format!("{}/{}", p.target, p.protocol))
            .or_insert_with(|| Some(vec![]))
            .get_or_insert_with(Vec::new)
            .push(binding);
    }
    body.exposed_ports = (!bindings.is_empty()).then(|| bindings.keys().cloned().collect());
    let host = body.host_config.get_or_insert_with(Default::default);
    host.binds = None;
    host.tmpfs = None;
    host.mounts = Some(
        d.volumes
            .iter()
            .map(|v| Mount {
                target: Some(v.target.clone()),
                source: (v.kind != VolumeKind::Tmpfs).then(|| v.source.clone()),
                typ: Some(match v.kind {
                    VolumeKind::Volume => MountType::VOLUME,
                    VolumeKind::Bind => MountType::BIND,
                    VolumeKind::Tmpfs => MountType::TMPFS,
                }),
                read_only: v.read_only.then_some(true),
                ..Default::default()
            })
            .collect(),
    );
    host.port_bindings = Some(bindings);
    host.restart_policy = Some(restart_policy(d.restart.as_deref()));
    host.memory = d.memory_limit;
    host.memory_reservation = d.memory_reservation;
    host.nano_cpus = d.cpus.map(|c| (c * 1e9).round() as i64);
    host.cpu_shares = d.cpu_shares;
    host.blkio_weight = d.blkio_weight;
    host.extra_hosts = Some(d.extra_hosts.clone());
    host.cap_add = Some(d.cap_add.clone());
    host.cap_drop = Some(d.cap_drop.clone());
    host.privileged = Some(d.privileged);
    host.init = d.init;
    host.shm_size = d.shm_size;
    host.security_opt = Some(d.security_opt.clone());
    host.devices = Some(
        d.devices
            .iter()
            .map(|s| {
                let mut part = s.splitn(3, ':');
                DeviceMapping {
                    path_on_host: part.next().map(String::from),
                    path_in_container: part.next().map(String::from),
                    cgroup_permissions: Some(part.next().unwrap_or("rwm").to_string()),
                }
            })
            .collect(),
    );
    if joins_another {
        return;
    }
    if let Some(mode) = &d.network_mode {
        host.network_mode = Some(mode.clone());
        body.networking_config = None;
    } else if let Some(first) = d.networks.keys().next() {
        host.network_mode = Some(first.clone());
        let endpoints = d
            .networks
            .iter()
            .map(|(network, aliases)| {
                let settings =
                    EndpointSettings { aliases: (!aliases.is_empty()).then(|| aliases.clone()), ..Default::default() };
                (network.clone(), settings)
            })
            .collect();
        body.networking_config = Some(NetworkingConfig { endpoints_config: Some(endpoints) });
    } else {
        host.network_mode = Some("bridge".into());
        body.networking_config = None;
    }
}
