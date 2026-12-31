//! `nucleoctl status`: what is running, which release it is, whether it is healthy, and where its state lives.

use std::fmt::Write as _;

use anyhow::{Context, anyhow, bail};
use serde::Serialize;

use crate::runtime::{ContainerDetail, Runtime};

/// Image labels a gateway release carries. The version and revision are the OCI standard labels; the pin is
/// the upstream release the build is based on.
const LABEL_VERSION: &str = "org.opencontainers.image.version";
const LABEL_REVISION: &str = "org.opencontainers.image.revision";
const LABEL_PIN: &str = "nucleo.pin";

#[derive(Debug, Serialize, PartialEq)]
pub struct Status {
    pub container: String,
    pub state: String,
    pub health: Option<String>,
    /// Whether the gateway answers `/readyz` as ready. It is asked only while Docker's health check is still
    /// starting, which can last a whole health interval after an update admitted the gateway on `/readyz`.
    pub ready: Option<bool>,
    pub started_at: Option<String>,
    pub image: String,
    pub digest: Option<String>,
    pub version: Option<String>,
    pub pin: Option<String>,
    pub revision: Option<String>,
    /// The channel the gateway's updates follow, when nucleoctl labelled it with one.
    pub channel: Option<String>,
    /// Seconds the runtime waits after SIGTERM before it kills the gateway; the runtime's default when absent.
    pub stop_timeout_s: Option<i64>,
    pub volumes: Vec<VolumeStatus>,
    /// Things that could not be read, said out loud rather than shown as blanks.
    pub warnings: Vec<String>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct VolumeStatus {
    pub name: String,
    pub destination: String,
    pub size_bytes: Option<i64>,
}

impl Status {
    /// Running, and either healthy, without a health check to say otherwise, or still starting by Docker's health
    /// check while the gateway itself says it is ready.
    pub fn is_healthy(&self) -> bool {
        self.state == "running"
            && match self.health.as_deref() {
                None | Some("healthy") => true,
                Some("starting") => self.ready == Some(true),
                Some(_) => false,
            }
    }
}

/// Reads the status of the gateway named `container`, or of the only gateway there is when no name is given.
/// How long status waits for volume sizes. Docker measures them by walking every volume, which on a busy host can take
/// minutes; status reports what it has rather than wait.
const SIZES_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

pub async fn status<R: Runtime>(runtime: &R, container: Option<&str>) -> anyhow::Result<Status> {
    status_within(runtime, container, SIZES_DEADLINE).await
}

async fn status_within<R: Runtime>(
    runtime: &R,
    container: Option<&str>,
    sizes_deadline: std::time::Duration,
) -> anyhow::Result<Status> {
    let name = match container {
        Some(name) => name.to_string(),
        None => find_the_gateway(runtime).await?,
    };
    let detail = runtime.container(&name).await?.ok_or_else(|| anyhow!("there is no container named {name}"))?;
    let mut warnings = Vec::new();
    let ready = if detail.state == "running" && detail.health.as_deref() == Some("starting") {
        Some(crate::ready::core_ready(runtime, &detail).await)
    } else {
        None
    };
    // A gateway with no named volume has no sizes to show, so Docker is not asked to measure anything.
    let measure =
        async { if detail.volumes.is_empty() { Ok(Default::default()) } else { runtime.volume_sizes().await } };
    let sizes = match tokio::time::timeout(sizes_deadline, measure).await {
        Ok(Ok(sizes)) => sizes,
        Ok(Err(err)) => {
            warnings.push(format!("volume sizes are unavailable: {err:#}"));
            Default::default()
        }
        Err(_) => {
            warnings.push(format!(
                "volume sizes are unavailable: Docker did not measure them within {} seconds",
                sizes_deadline.as_secs_f64()
            ));
            Default::default()
        }
    };
    Ok(build(detail, ready, |volume| sizes.get(volume).copied().filter(|size| *size >= 0), warnings))
}

pub async fn find_the_gateway<R: Runtime>(runtime: &R) -> anyhow::Result<String> {
    let mut gateways = runtime.gateway_containers().await.context("listing containers")?;
    // The container an update keeps for rollback is not a second install.
    gateways.retain(|c| !c.name.ends_with(crate::update::PREVIOUS_SUFFIX));
    match gateways.as_slice() {
        [] => bail!(
            "no Núcleo install found: no container runs a nucleo-gateway image. \
             Pass --container NAME if yours runs under another image name."
        ),
        [only] => Ok(only.name.clone()),
        many => {
            let names: Vec<&str> = many.iter().map(|c| c.name.as_str()).collect();
            bail!(
                "{} containers run a nucleo-gateway image ({}); pass --container NAME to pick one",
                names.len(),
                names.join(", ")
            )
        }
    }
}

fn build(
    detail: ContainerDetail,
    ready: Option<bool>,
    size_of: impl Fn(&str) -> Option<i64>,
    mut warnings: Vec<String>,
) -> Status {
    let label = |key: &str| detail.image_labels.get(key).cloned();
    let version = label(LABEL_VERSION);
    if version.is_none() {
        warnings.push(format!("the image carries no {LABEL_VERSION} label, so its release is unknown"));
    }
    Status {
        version,
        pin: label(LABEL_PIN),
        revision: label(LABEL_REVISION),
        channel: detail.labels.get(crate::release::LABEL_CHANNEL).cloned(),
        stop_timeout_s: detail.stop_timeout_s,
        volumes: detail
            .volumes
            .iter()
            .map(|v| VolumeStatus {
                name: v.name.clone(),
                destination: v.destination.clone(),
                size_bytes: size_of(&v.name),
            })
            .collect(),
        container: detail.name,
        // Docker keeps the last health verdict after a container stops; it says nothing about a stopped one.
        health: detail.health.filter(|_| detail.state == "running"),
        ready,
        state: detail.state,
        started_at: detail.started_at,
        image: detail.image,
        digest: detail.repo_digest,
        warnings,
    }
}

/// The status as aligned text for a person.
pub fn render(status: &Status) -> String {
    let mut out = String::new();
    let mut row = |key: &str, value: String| {
        let _ = writeln!(out, "{key:<10} {value}");
    };
    row("Container", status.container.clone());
    let mut state = status.state.clone();
    if let Some(health) = &status.health {
        state = format!("{state}, {health}");
    }
    match status.ready {
        Some(true) => state.push_str(", ready on /readyz"),
        Some(false) => state.push_str(", not ready on /readyz"),
        None => {}
    }
    if let Some(started) = &status.started_at {
        state = format!("{state} (started {started})");
    }
    row("State", state);
    row("Image", status.image.clone());
    if let Some(digest) = &status.digest {
        row("Digest", digest.clone());
    }
    let mut version = status.version.clone().unwrap_or_else(|| "unknown".into());
    let details: Vec<String> = [
        status.pin.as_ref().map(|p| format!("pin {p}")),
        status.revision.as_ref().map(|r| format!("revision {}", &r[..r.len().min(12)])),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !details.is_empty() {
        version = format!("{version} ({})", details.join(", "));
    }
    row("Version", version);
    row(
        "Stop",
        match status.stop_timeout_s {
            Some(s) => format!("{s} s timeout"),
            None => "the runtime's default timeout".into(),
        },
    );
    if let Some(channel) = &status.channel {
        row("Channel", channel.clone());
    }
    if status.volumes.is_empty() {
        row("Volume", "none: this gateway keeps no state in a named volume".into());
    }
    for volume in &status.volumes {
        let size = volume.size_bytes.map(|b| format!(" ({})", human_size(b))).unwrap_or_default();
        row("Volume", format!("{} -> {}{size}", volume.name, volume.destination));
    }
    for warning in &status.warnings {
        row("Warning", warning.clone());
    }
    out
}

fn human_size(bytes: i64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{size:.1} {}", UNITS[unit]) }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::runtime::{Container, GatewaySpec, LocalImage, OneOff, Recreate, RunOutput, VolumeMount};

    /// A runtime holding fixed answers, so every case here runs without Docker.
    #[derive(Default)]
    struct Fake {
        gateways: Vec<Container>,
        details: Vec<ContainerDetail>,
        sizes: Option<BTreeMap<String, i64>>,
        /// Measuring volumes takes this long, as it can on a busy host.
        slow: Option<std::time::Duration>,
    }

    impl Runtime for Fake {
        async fn gateway_containers(&self) -> anyhow::Result<Vec<Container>> {
            Ok(self.gateways.clone())
        }
        async fn container(&self, name: &str) -> anyhow::Result<Option<ContainerDetail>> {
            Ok(self.details.iter().find(|d| d.name == name).cloned())
        }
        async fn volume_sizes(&self) -> anyhow::Result<BTreeMap<String, i64>> {
            if let Some(slow) = self.slow {
                tokio::time::sleep(slow).await;
            }
            self.sizes.clone().ok_or_else(|| anyhow!("this runtime cannot measure volumes"))
        }
        // status never changes anything, so none of these is reached.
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
        async fn env_matching(&self, _: &str, _: &BTreeMap<String, String>) -> anyhow::Result<Vec<String>> {
            unreachable!()
        }
        async fn pull(&self, _: &str, _: &mut dyn FnMut(&str)) -> anyhow::Result<()> {
            unreachable!()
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
            unreachable!()
        }
        async fn create_volume(&self, _: &str, _: &BTreeMap<String, String>) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn remove_volume(&self, _: &str) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn run_once(&self, _: &OneOff) -> anyhow::Result<RunOutput> {
            unreachable!()
        }
        async fn create_gateway(&self, _: &GatewaySpec) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn start(&self, _: &str) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn stop(&self, _: &str) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn rename(&self, _: &str, _: &str) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn remove_container(&self, _: &str) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn exec(&self, name: &str, command: &[String], _: &[String]) -> anyhow::Result<RunOutput> {
            if command.get(2).is_some_and(|script| script.contains("/readyz")) {
                let status = if name == "still-starting" { 503 } else { 200 };
                let answer = serde_json::json!({ "port": 18789, "status": status, "body": "{}" });
                return Ok(RunOutput { stdout: answer.to_string(), ..Default::default() });
            }
            unreachable!()
        }
        async fn read_file(&self, _: &str, _: &str) -> anyhow::Result<Vec<u8>> {
            unreachable!()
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

    fn gateway(name: &str) -> (Container, ContainerDetail) {
        let image = "ghcr.io/example/nucleo-gateway:1.2.3".to_string();
        let labels = [(LABEL_VERSION, "1.2.3"), (LABEL_PIN, "v2026.12.12"), (LABEL_REVISION, "0123456789abcdef0123")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        (
            Container { name: name.into(), image: image.clone() },
            ContainerDetail {
                name: name.into(),
                image,
                repo_digest: Some("ghcr.io/example/nucleo-gateway@sha256:feed".into()),
                state: "running".into(),
                health: Some("healthy".into()),
                started_at: Some("2026-12-16T07:10:25Z".into()),
                image_labels: labels,
                volumes: vec![VolumeMount { name: "gateway-state".into(), destination: "/state".into() }],
                ..Default::default()
            },
        )
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap().block_on(future)
    }

    #[test]
    fn finds_the_only_gateway_and_reads_its_release_from_the_image_labels() {
        let (c, d) = gateway("home");
        let fake = Fake {
            gateways: vec![c],
            details: vec![d],
            sizes: Some([("gateway-state".into(), 3 * 1024 * 1024)].into()),
            slow: None,
        };
        let s = block_on(status(&fake, None)).unwrap();
        assert_eq!(s.container, "home");
        assert_eq!(s.version.as_deref(), Some("1.2.3"));
        assert_eq!(s.pin.as_deref(), Some("v2026.12.12"));
        assert_eq!(s.volumes[0].size_bytes, Some(3 * 1024 * 1024));
        assert!(s.warnings.is_empty());
        assert!(s.is_healthy());
        let text = render(&s);
        assert!(text.contains("running, healthy"), "{text}");
        assert!(text.contains("1.2.3 (pin v2026.12.12, revision 0123456789ab)"), "{text}");
        assert!(text.contains("gateway-state -> /state (3.0 MB)"), "{text}");
    }

    #[test]
    fn says_plainly_when_there_is_no_install() {
        let err = block_on(status(&Fake::default(), None)).unwrap_err().to_string();
        assert!(err.contains("no Núcleo install found"), "{err}");
    }

    #[test]
    fn refuses_to_guess_between_two_gateways() {
        let (a, da) = gateway("one");
        let (b, db) = gateway("two");
        let fake = Fake { gateways: vec![a, b], details: vec![da, db], ..Default::default() };
        let err = block_on(status(&fake, None)).unwrap_err().to_string();
        assert!(err.contains("one, two") && err.contains("--container"), "{err}");
        assert_eq!(block_on(status(&fake, Some("two"))).unwrap().container, "two");
    }

    #[test]
    fn a_named_container_that_does_not_exist_is_an_error() {
        let err = block_on(status(&Fake::default(), Some("missing"))).unwrap_err().to_string();
        assert!(err.contains("no container named missing"), "{err}");
    }

    #[test]
    fn unhealthy_or_stopped_is_not_healthy_and_no_health_check_is() {
        let (c, mut d) = gateway("home");
        d.health = Some("unhealthy".into());
        let fake =
            Fake { gateways: vec![c.clone()], details: vec![d.clone()], sizes: Some(Default::default()), slow: None };
        assert!(!block_on(status(&fake, None)).unwrap().is_healthy());
        d.state = "exited".into();
        let fake =
            Fake { gateways: vec![c.clone()], details: vec![d.clone()], sizes: Some(Default::default()), slow: None };
        let stopped = block_on(status(&fake, None)).unwrap();
        assert!(!stopped.is_healthy());
        assert_eq!(stopped.health, None, "a stopped container's last health verdict is not shown");
        d.health = None;
        let fake =
            Fake { gateways: vec![c.clone()], details: vec![d.clone()], sizes: Some(Default::default()), slow: None };
        assert!(!block_on(status(&fake, None)).unwrap().is_healthy());
        d.state = "running".into();
        let fake = Fake { gateways: vec![c], details: vec![d], sizes: Some(Default::default()), slow: None };
        assert!(block_on(status(&fake, None)).unwrap().is_healthy());
    }

    #[test]
    fn a_gateway_docker_still_calls_starting_is_up_once_it_says_it_is_ready() {
        for (name, up) in [("home", true), ("still-starting", false)] {
            let (c, mut d) = gateway(name);
            d.health = Some("starting".into());
            let fake = Fake { gateways: vec![c], details: vec![d], sizes: Some(Default::default()), slow: None };
            let s = block_on(status(&fake, None)).unwrap();
            assert_eq!((s.ready, s.is_healthy()), (Some(up), up), "{name}");
            let shown =
                if up { "running, starting, ready on /readyz" } else { "running, starting, not ready on /readyz" };
            assert!(render(&s).contains(shown), "{}", render(&s));
        }
        let (c, d) = gateway("home");
        let fake = Fake { gateways: vec![c], details: vec![d], sizes: Some(Default::default()), slow: None };
        assert_eq!(block_on(status(&fake, None)).unwrap().ready, None, "a healthy gateway is not asked");
    }

    #[test]
    fn what_cannot_be_read_becomes_a_warning_not_a_blank() {
        let (c, mut d) = gateway("home");
        d.image_labels.clear();
        let fake = Fake { gateways: vec![c], details: vec![d], sizes: None, slow: None };
        let s = block_on(status(&fake, None)).unwrap();
        assert_eq!(s.volumes[0].size_bytes, None);
        assert_eq!(s.warnings.len(), 2, "{:?}", s.warnings);
        let text = render(&s);
        assert!(text.contains("Version    unknown"), "{text}");
        assert!(text.contains("Warning    volume sizes are unavailable"), "{text}");
    }

    #[test]
    fn slow_volume_sizes_become_a_warning_not_a_wait() {
        let (c, d) = gateway("home");
        let fake = Fake {
            gateways: vec![c],
            details: vec![d],
            sizes: Some(Default::default()),
            slow: Some(std::time::Duration::from_secs(5)),
        };
        let started = std::time::Instant::now();
        let s = block_on(status_within(&fake, None, std::time::Duration::from_millis(50))).unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "status waited {:?}", started.elapsed());
        assert_eq!(s.volumes[0].size_bytes, None);
        assert!(s.warnings.iter().any(|w| w.contains("did not measure them within 0.05 seconds")), "{:?}", s.warnings);

        let (c, mut d) = gateway("home");
        d.volumes.clear();
        let fake =
            Fake { gateways: vec![c], details: vec![d], sizes: None, slow: Some(std::time::Duration::from_secs(5)) };
        let s = block_on(status_within(&fake, None, std::time::Duration::from_secs(10))).unwrap();
        assert!(
            s.warnings.iter().all(|w| !w.contains("volume sizes")),
            "no volume, so nothing is measured: {:?}",
            s.warnings
        );
    }

    #[test]
    fn json_output_names_every_field() {
        let (c, d) = gateway("home");
        let fake = Fake { gateways: vec![c], details: vec![d], sizes: Some(Default::default()), slow: None };
        let value = serde_json::to_value(block_on(status(&fake, None)).unwrap()).unwrap();
        for key in [
            "container",
            "state",
            "health",
            "ready",
            "image",
            "digest",
            "version",
            "pin",
            "revision",
            "volumes",
            "warnings",
        ] {
            assert!(value.get(key).is_some(), "missing {key}");
        }
    }

    #[test]
    fn sizes_read_as_a_person_would_write_them() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(9 * 1024 * 1024 * 1024), "9.0 GB");
    }
}
