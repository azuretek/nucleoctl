//! What every command needs from the place a gateway runs, independent of what that place is.
//!
//! Docker is the first implementation (`docker.rs`); a Kubernetes one can follow without changing a
//! command, because commands only ever see this trait and the plain types below.

use std::collections::BTreeMap;

/// The image repository that identifies a gateway container, whatever registry or tag it came from.
pub const GATEWAY_IMAGE: &str = "nucleo-gateway";

/// A container as a listing shows it: enough to recognise a gateway and name it.
#[derive(Debug, Clone, PartialEq)]
pub struct Container {
    pub name: String,
    pub image: String,
}

/// A named volume mounted into a container.
#[derive(Debug, Clone, PartialEq)]
pub struct VolumeMount {
    pub name: String,
    pub destination: String,
}

/// One container in detail, with the labels of the image it runs.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ContainerDetail {
    pub name: String,
    /// The image reference the container was created from, such as `ghcr.io/owner/nucleo-gateway:1.2.3`.
    pub image: String,
    /// The image's content digest in its registry, when the image was pulled from one.
    pub repo_digest: Option<String>,
    /// `running`, `exited`, `restarting` and so on.
    pub state: String,
    /// The image health check's verdict (`healthy`, `starting`, `unhealthy`), or `None` with no health check.
    pub health: Option<String>,
    pub started_at: Option<String>,
    pub image_labels: BTreeMap<String, String>,
    pub volumes: Vec<VolumeMount>,
    /// The container's own labels, which include those it inherited from its image.
    pub labels: BTreeMap<String, String>,
    /// The command the container runs (its `Cmd`).
    pub command: Vec<String>,
    /// The first published port, when there is one.
    pub port: Option<PortMapping>,
    /// Seconds the runtime waits after SIGTERM before it kills the container; `None` is the runtime's default.
    pub stop_timeout_s: Option<i64>,
}

/// A container port published on a host address and port.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PortMapping {
    pub listen: String,
    pub host_port: u16,
    pub container_port: u16,
}

/// A short-lived container that runs one command to completion against a volume, then is removed.
#[derive(Debug, Clone, PartialEq)]
pub struct OneOff {
    pub image: String,
    /// Replaces the image's entrypoint, so `command` is the whole command line.
    pub command: Vec<String>,
    /// Named volumes and where each is mounted.
    pub volumes: Vec<VolumeMount>,
    /// The user to run as, such as `0:0`; the image's own user when `None`.
    pub user: Option<String>,
    /// Files copied into the container before it starts, as (absolute path, content): how a secret reaches the
    /// command without appearing on its command line or in its environment.
    pub files: Vec<(String, Vec<u8>)>,
}

/// What a one-off command or an exec printed, and how it exited.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RunOutput {
    pub code: i64,
    pub stdout: String,
    pub stderr: String,
}

/// Everything needed to create the long-running gateway container.
#[derive(Debug, Clone, PartialEq)]
pub struct GatewaySpec {
    pub name: String,
    pub image: String,
    pub command: Vec<String>,
    pub volume: VolumeMount,
    /// The host address and port the gateway's port is published on.
    pub listen: String,
    pub host_port: u16,
    pub container_port: u16,
    pub labels: BTreeMap<String, String>,
    /// Seconds the runtime waits after SIGTERM before it kills the gateway, also told to the gateway itself.
    pub stop_timeout_s: i64,
}

/// How a new container differs from the container whose settings it copies.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Recreate {
    /// The new container's image; the old container's image when `None`.
    pub image: Option<String>,
    /// Labels set on the new container, over the old container's own.
    pub labels: BTreeMap<String, String>,
    /// The old container's labels that start with any of these are left off.
    pub drop_label_prefixes: Vec<String>,
    /// Join this container's network namespace, in place of the old container's networking.
    pub network_of: Option<String>,
    /// Environment variables set on the new container, each replacing the old container's value for that name.
    pub env: BTreeMap<String, String>,
    /// Environment variables the old container set that the new one leaves out.
    pub unset: Vec<String>,
    /// The new container's stop timeout in seconds; the old container's when `None`.
    pub stop_timeout_s: Option<i64>,
    /// A definition from a Compose file written over the old container's settings: what the format carries comes
    /// from it, and the rest is carried over.
    pub desired: Option<crate::spec::Service>,
}

/// A variable in a container's environment, by name only: nucleoctl never reads a value back out.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct EnvName {
    pub name: String,
    /// Supplied by the image rather than set on the container.
    pub from_image: bool,
}

/// A container's `NAME=value` environment without the variables `unset` names.
pub fn without(env: Vec<String>, unset: &[String]) -> Vec<String> {
    env.into_iter()
        .filter(|e| !unset.iter().any(|n| e.split_once('=').map_or(e.as_str(), |(name, _)| name) == n))
        .collect()
}

/// A container's `NAME=value` environment with `set` applied: a name in `set` takes its value from there, and every
/// other entry stays as it was.
pub fn with_env(env: Vec<String>, set: &BTreeMap<String, String>) -> Vec<String> {
    let mut env: Vec<String> =
        env.into_iter().filter(|e| !set.contains_key(e.split_once('=').map_or(e.as_str(), |(name, _)| name))).collect();
    env.extend(set.iter().map(|(name, value)| format!("{name}={value}")));
    env
}

/// An image already on this machine.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LocalImage {
    pub labels: BTreeMap<String, String>,
    /// Whether it came from a registry, so pulling it again is meaningful; a locally built image did not.
    pub from_registry: bool,
}

#[allow(async_fn_in_trait)] // only ever used through generics, never as a trait object
pub trait Runtime {
    /// Every container, running or not, whose image is a gateway image.
    async fn gateway_containers(&self) -> anyhow::Result<Vec<Container>>;
    /// One container by name, or `None` when there is no such container.
    async fn container(&self, name: &str) -> anyhow::Result<Option<ContainerDetail>>;
    /// The size in bytes of each named volume the runtime can measure.
    async fn volume_sizes(&self) -> anyhow::Result<BTreeMap<String, i64>>;
    /// The last `lines` lines a container logged, standard output and error together.
    async fn logs_tail(&self, name: &str, lines: usize) -> anyhow::Result<String>;
    /// Pulls an image, reporting progress lines as they arrive.
    async fn pull(&self, image: &str, progress: &mut dyn FnMut(&str)) -> anyhow::Result<()>;
    /// Builds an image from a tar of a build context holding a Dockerfile, reporting each build step, and returns
    /// the image's id.
    async fn build(
        &self,
        context: Vec<u8>,
        args: &BTreeMap<String, String>,
        progress: &mut dyn FnMut(&str),
    ) -> anyhow::Result<String>;
    /// Gives an image another reference, such as `nucleo-gateway:0.0.1-dev.8-local`.
    async fn tag(&self, image: &str, reference: &str) -> anyhow::Result<()>;
    async fn volume_exists(&self, name: &str) -> anyhow::Result<bool>;
    async fn create_volume(&self, name: &str, labels: &BTreeMap<String, String>) -> anyhow::Result<()>;
    async fn remove_volume(&self, name: &str) -> anyhow::Result<()>;
    /// Runs a command in a fresh container from `image` and removes the container afterwards.
    async fn run_once(&self, spec: &OneOff) -> anyhow::Result<RunOutput>;
    async fn create_gateway(&self, spec: &GatewaySpec) -> anyhow::Result<()>;
    async fn start(&self, name: &str) -> anyhow::Result<()>;
    async fn stop(&self, name: &str) -> anyhow::Result<()>;
    async fn rename(&self, name: &str, new_name: &str) -> anyhow::Result<()>;
    /// Stops and removes a container, whatever its state.
    async fn remove_container(&self, name: &str) -> anyhow::Result<()>;
    /// Runs a command inside a running container; `env` is set for that command alone.
    async fn exec(&self, name: &str, command: &[String], env: &[String]) -> anyhow::Result<RunOutput>;
    /// Runs a command in a running container with `input` on its standard input, so a value never appears in its
    /// arguments or environment.
    async fn exec_input(&self, name: &str, command: &[String], input: &[u8]) -> anyhow::Result<RunOutput>;
    /// Creates a container from its definition alone, with these environment values, in another's network
    /// namespace when one is named.
    async fn create_from(
        &self,
        service: &crate::spec::Service,
        network_of: Option<&str>,
        env: &BTreeMap<String, String>,
    ) -> anyhow::Result<()>;
    /// A container's definition as nucleoctl writes it down, its environment by name only.
    async fn definition(&self, name: &str) -> anyhow::Result<crate::spec::Service>;
    /// The names in a container's environment, and whether each came from its image.
    async fn env_names(&self, name: &str) -> anyhow::Result<Vec<EnvName>>;
    /// The names among `values` that a container sets to exactly that value. Only names come back, so a value is
    /// compared inside the engine's answer and never leaves it.
    async fn env_matching(
        &self,
        name: &str,
        values: &std::collections::BTreeMap<String, String>,
    ) -> anyhow::Result<Vec<String>>;
    /// Reads one file out of a container, running or not.
    async fn read_file(&self, name: &str, path: &str) -> anyhow::Result<Vec<u8>>;
    /// An image on this machine, or `None` when it would have to be pulled.
    async fn local_image(&self, image: &str) -> anyhow::Result<Option<LocalImage>>;
    /// Creates `name` with every setting of the container `from` (environment, mounts, networks, ports, limits,
    /// restart policy), changed only as `change` says. Settings the old image supplied are left for the new image
    /// to supply, so a new release's own environment and health check take effect.
    async fn recreate(&self, from: &str, name: &str, change: &Recreate) -> anyhow::Result<()>;
    /// The containers that run inside `name`'s network namespace, which lose their network whenever it restarts.
    /// Empty when there is no container `name`.
    async fn sharing_network_of(&self, name: &str) -> anyhow::Result<Vec<String>>;
}

/// Whether an image reference names the gateway image, from any registry, with any tag or digest.
pub fn is_gateway_image(image: &str) -> bool {
    let without_digest = image.split('@').next().unwrap_or(image);
    // A tag follows the last ':' only when no '/' comes after it; a ':' before a '/' is a registry port.
    let repo = match without_digest.rfind(':') {
        Some(i) if !without_digest[i..].contains('/') => &without_digest[..i],
        _ => without_digest,
    };
    repo.rsplit('/').next() == Some(GATEWAY_IMAGE)
}

#[cfg(test)]
mod tests {
    #[test]
    fn sets_an_environment_variable_over_the_old_value_and_keeps_the_rest() {
        let set = std::collections::BTreeMap::from([("API_KEY".to_string(), "new=value".to_string())]);
        let env = super::with_env(vec!["API_KEY=old".into(), "OTHER=kept".into(), "FLAG".into()], &set);
        assert_eq!(env, ["OTHER=kept", "FLAG", "API_KEY=new=value"]);
    }

    use super::is_gateway_image;

    #[test]
    fn recognises_the_gateway_image_from_any_registry_tag_or_digest() {
        for image in [
            "nucleo-gateway",
            "nucleo-gateway:latest",
            "ghcr.io/example/nucleo-gateway:0.0.1-dev.137",
            "registry.example:5000/team/nucleo-gateway",
            "registry.example:5000/team/nucleo-gateway:1.0",
            "ghcr.io/example/nucleo-gateway@sha256:0123abcd",
            "ghcr.io/example/nucleo-gateway:1.0@sha256:0123abcd",
        ] {
            assert!(is_gateway_image(image), "{image}");
        }
    }

    #[test]
    fn does_not_mistake_similar_names_for_the_gateway() {
        for image in [
            "nucleo-gateway-proxy",
            "ghcr.io/example/nucleo-docker-proxy:1",
            "registry.example:5000/nucleo-gateway/other",
            "openclaw-gateway:latest",
            "",
        ] {
            assert!(!is_gateway_image(image), "{image}");
        }
    }
}
