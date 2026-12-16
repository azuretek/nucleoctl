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
}

#[allow(async_fn_in_trait)] // only ever used through generics, never as a trait object
pub trait Runtime {
    /// Every container, running or not, whose image is a gateway image.
    async fn gateway_containers(&self) -> anyhow::Result<Vec<Container>>;
    /// One container by name, or `None` when there is no such container.
    async fn container(&self, name: &str) -> anyhow::Result<Option<ContainerDetail>>;
    /// The size in bytes of each named volume the runtime can measure.
    async fn volume_sizes(&self) -> anyhow::Result<BTreeMap<String, i64>>;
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
