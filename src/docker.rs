//! The Docker runtime: talks to the local Docker Engine API over its socket (a named pipe on Windows), the
//! same way the `docker` CLI does, honouring `DOCKER_HOST`.

use std::collections::BTreeMap;

use anyhow::Context;
use bollard::Docker;
use bollard::query_parameters::{DataUsageOptionsBuilder, ListContainersOptionsBuilder};

use crate::runtime::{Container, ContainerDetail, Runtime, VolumeMount, is_gateway_image};

pub struct DockerRuntime {
    docker: Docker,
}

impl DockerRuntime {
    /// Connects and pings the engine, so an unreachable Docker is one clear error before any command runs.
    pub async fn connect() -> anyhow::Result<Self> {
        // A missing socket fails while connecting and a stopped engine fails the ping; both get the same hint.
        let unreachable = || format!("cannot reach Docker at {} (is Docker installed and running?)", docker_host());
        let docker = Docker::connect_with_local_defaults().with_context(unreachable)?;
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
        Ok(containers
            .into_iter()
            .filter_map(|c| {
                let image = c.image?;
                let name = c.names?.into_iter().next()?.trim_start_matches('/').to_string();
                is_gateway_image(&image).then_some(Container { name, image })
            })
            .collect())
    }

    async fn container(&self, name: &str) -> anyhow::Result<Option<ContainerDetail>> {
        let inspect = match self.docker.inspect_container(name, None).await {
            Ok(inspect) => inspect,
            Err(bollard::errors::Error::DockerResponseServerError { status_code: 404, .. }) => return Ok(None),
            Err(err) => return Err(err).with_context(|| format!("inspecting container {name}")),
        };
        let state = inspect.state.unwrap_or_default();
        let image = inspect.config.and_then(|c| c.image).unwrap_or_default();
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
}
