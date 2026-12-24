//! `nucleoctl spec`: the gateway and the containers in its network, written as a Docker Compose file or as Kubernetes
//! manifests. It only reads. No environment value is ever written: each variable is named and its value left to be
//! supplied, as `${NAME}` in Compose and from a Secret in Kubernetes.

use std::collections::BTreeMap;

use serde_yaml_ng::{Mapping, Value};

use crate::runtime::Runtime;

/// One container's definition, as nucleoctl can write it down.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Service {
    /// The container's name.
    pub name: String,
    pub image: String,
    pub entrypoint: Option<Vec<String>>,
    pub command: Option<Vec<String>>,
    /// The environment variables the container sets itself, by name only; the image's own are left to the image.
    pub environment: Vec<String>,
    pub volumes: Vec<VolumeEntry>,
    pub ports: Vec<PortEntry>,
    /// The networks the container joins, each with the aliases it was given.
    pub networks: BTreeMap<String, Vec<String>>,
    /// Runs in the gateway's network namespace.
    pub shares_gateway_network: bool,
    /// `host` or `none`, when the container uses one.
    pub network_mode: Option<String>,
    pub healthcheck: Option<Health>,
    pub restart: Option<String>,
    pub labels: BTreeMap<String, String>,
    pub hostname: Option<String>,
    pub user: Option<String>,
    pub working_dir: Option<String>,
    pub stop_signal: Option<String>,
    pub stop_grace_seconds: Option<i64>,
    pub memory_limit: Option<i64>,
    pub memory_reservation: Option<i64>,
    pub cpus: Option<f64>,
    /// The container's CPU weight against others, Docker's default being 1024.
    pub cpu_shares: Option<i64>,
    /// The container's block IO weight against others, 10 to 1000.
    pub blkio_weight: Option<u16>,
    pub extra_hosts: Vec<String>,
    pub cap_add: Vec<String>,
    pub cap_drop: Vec<String>,
    pub privileged: bool,
    pub init: Option<bool>,
    pub shm_size: Option<i64>,
    pub devices: Vec<String>,
    pub security_opt: Vec<String>,
    /// Settings the container has that this format does not write, named so nothing is lost without a word.
    pub unexpressed: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum VolumeKind {
    /// A Docker named volume.
    Volume,
    /// A folder or file on the host.
    Bind,
    /// Memory-backed.
    Tmpfs,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VolumeEntry {
    pub kind: VolumeKind,
    /// The volume's name or the host path; empty for tmpfs.
    pub source: String,
    pub target: String,
    pub read_only: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PortEntry {
    pub host_ip: Option<String>,
    pub published: Option<u16>,
    pub target: u16,
    pub protocol: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Health {
    /// Docker's form: `["CMD", ...]` or `["CMD-SHELL", "..."]`.
    pub test: Vec<String>,
    pub interval_seconds: Option<i64>,
    pub timeout_seconds: Option<i64>,
    pub retries: Option<i64>,
    pub start_period_seconds: Option<i64>,
    /// How often to check during the start period, when it differs from the interval.
    pub start_interval_seconds: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum Format {
    #[default]
    Compose,
    Kubernetes,
}

/// The gateway and every long-running container in its network namespace.
pub async fn read<R: Runtime>(runtime: &R, gateway: &str) -> anyhow::Result<(Service, Vec<Service>)> {
    let main = runtime.definition(gateway).await?;
    let mut sidecars = vec![];
    for name in runtime.sharing_network_of(gateway).await? {
        let mut sidecar = runtime.definition(&name).await?;
        sidecar.shares_gateway_network = true;
        sidecars.push(sidecar);
    }
    Ok((main, sidecars))
}

fn val(s: impl Into<String>) -> Value {
    Value::String(s.into())
}

fn seq(items: impl IntoIterator<Item = Value>) -> Value {
    Value::Sequence(items.into_iter().collect())
}

/// A mapping from key and value pairs, leaving out the absent ones.
fn map(pairs: Vec<(&str, Option<Value>)>) -> Value {
    let mut m = Mapping::new();
    for (k, v) in pairs {
        if let Some(v) = v {
            m.insert(val(k), v);
        }
    }
    Value::Mapping(m)
}

fn nonempty<T>(v: &[T], f: impl Fn(&T) -> Value) -> Option<Value> {
    (!v.is_empty()).then(|| seq(v.iter().map(f)))
}

fn seconds(s: i64) -> String {
    format!("{s}s")
}

/// A Compose service name: letters, digits, dots, dashes and underscores.
fn service_key(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '-' }).collect()
}

/// A Kubernetes object name: lowercase letters, digits and dashes, starting and ending with a letter or digit.
pub fn k8s_name(name: &str) -> String {
    let s: String =
        name.to_ascii_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let s = s.trim_matches('-').to_string();
    if s.is_empty() { "nucleo".into() } else { s.chars().take(63).collect() }
}

fn compose_service(s: &Service) -> Value {
    let environment = (!s.environment.is_empty()).then(|| {
        let mut m = Mapping::new();
        for name in &s.environment {
            m.insert(val(name), val(format!("${{{name}}}")));
        }
        Value::Mapping(m)
    });
    let volumes = nonempty(&s.volumes, |v| match v.kind {
        VolumeKind::Tmpfs => map(vec![("type", Some(val("tmpfs"))), ("target", Some(val(&v.target)))]),
        _ => map(vec![
            ("type", Some(val(if v.kind == VolumeKind::Bind { "bind" } else { "volume" }))),
            ("source", Some(val(&v.source))),
            ("target", Some(val(&v.target))),
            ("read_only", v.read_only.then_some(Value::Bool(true))),
        ]),
    });
    let ports = nonempty(&s.ports, |p| {
        map(vec![
            ("target", Some(Value::Number(p.target.into()))),
            ("published", p.published.map(|n| val(n.to_string()))),
            ("host_ip", p.host_ip.clone().filter(|ip| !ip.is_empty()).map(val)),
            ("protocol", Some(val(&p.protocol))),
        ])
    });
    let networks = (!s.shares_gateway_network && !s.networks.is_empty()).then(|| {
        let mut m = Mapping::new();
        for (net, aliases) in &s.networks {
            let entry = map(vec![("aliases", nonempty(aliases, |a| val(a)))]);
            m.insert(val(net), if entry.as_mapping().is_some_and(Mapping::is_empty) { Value::Null } else { entry });
        }
        Value::Mapping(m)
    });
    let network_mode =
        if s.shares_gateway_network { Some(val("service:gateway")) } else { s.network_mode.clone().map(val) };
    let healthcheck = s.healthcheck.as_ref().map(|h| {
        map(vec![
            ("test", Some(seq(h.test.iter().map(val)))),
            ("interval", h.interval_seconds.map(|n| val(seconds(n)))),
            ("timeout", h.timeout_seconds.map(|n| val(seconds(n)))),
            ("retries", h.retries.map(|n| Value::Number(n.into()))),
            ("start_period", h.start_period_seconds.map(|n| val(seconds(n)))),
            ("start_interval", h.start_interval_seconds.map(|n| val(seconds(n)))),
        ])
    });
    let labels = (!s.labels.is_empty()).then(|| {
        let mut m = Mapping::new();
        for (k, v) in &s.labels {
            m.insert(val(k), val(v));
        }
        Value::Mapping(m)
    });
    map(vec![
        ("container_name", Some(val(&s.name))),
        ("image", Some(val(&s.image))),
        ("entrypoint", s.entrypoint.as_ref().map(|v| seq(v.iter().map(val)))),
        ("command", s.command.as_ref().map(|v| seq(v.iter().map(val)))),
        ("hostname", s.hostname.clone().map(val)),
        ("user", s.user.clone().map(val)),
        ("working_dir", s.working_dir.clone().map(val)),
        ("environment", environment),
        ("volumes", volumes),
        ("ports", ports),
        ("network_mode", network_mode),
        ("networks", networks),
        ("extra_hosts", nonempty(&s.extra_hosts, |h| val(h))),
        ("healthcheck", healthcheck),
        ("restart", s.restart.clone().map(val)),
        ("stop_signal", s.stop_signal.clone().map(val)),
        ("stop_grace_period", s.stop_grace_seconds.map(|n| val(seconds(n)))),
        ("mem_limit", s.memory_limit.map(|n| Value::Number(n.into()))),
        ("mem_reservation", s.memory_reservation.map(|n| Value::Number(n.into()))),
        ("cpus", s.cpus.map(|c| Value::Number(c.into()))),
        ("cpu_shares", s.cpu_shares.map(|n| Value::Number(n.into()))),
        ("blkio_config", s.blkio_weight.map(|w| map(vec![("weight", Some(Value::Number(w.into())))]))),
        ("shm_size", s.shm_size.map(|n| Value::Number(n.into()))),
        ("init", s.init.map(Value::Bool)),
        ("privileged", s.privileged.then_some(Value::Bool(true))),
        ("cap_add", nonempty(&s.cap_add, |c| val(c))),
        ("cap_drop", nonempty(&s.cap_drop, |c| val(c))),
        ("devices", nonempty(&s.devices, |d| val(d))),
        ("security_opt", nonempty(&s.security_opt, |o| val(o))),
        ("labels", labels),
    ])
}

fn header(gateway: &Service, sidecars: &[Service], lines: &[String]) -> String {
    let mut out =
        String::from("# Written by nucleoctl spec from the running containers. No environment value is shown.\n");
    for line in lines {
        out.push_str(&format!("# {line}\n"));
    }
    for s in std::iter::once(gateway).chain(sidecars) {
        if !s.unexpressed.is_empty() {
            out.push_str(&format!(
                "# {} also has settings this file does not write: {}\n",
                s.name,
                s.unexpressed.join(", ")
            ));
        }
    }
    out
}

/// The gateway and its sidecars as a Docker Compose file. The volumes and networks are the existing ones, marked
/// external, so the file names them rather than making new ones.
pub fn compose(gateway: &Service, sidecars: &[Service]) -> anyhow::Result<String> {
    let mut services = Mapping::new();
    services.insert(val("gateway"), compose_service(gateway));
    for s in sidecars {
        services.insert(val(service_key(&s.name)), compose_service(s));
    }
    let all = || std::iter::once(gateway).chain(sidecars);
    let mut volumes = Mapping::new();
    for v in all().flat_map(|s| &s.volumes).filter(|v| v.kind == VolumeKind::Volume) {
        volumes
            .insert(val(&v.source), map(vec![("external", Some(Value::Bool(true))), ("name", Some(val(&v.source)))]));
    }
    let mut networks = Mapping::new();
    for net in all().filter(|s| !s.shares_gateway_network).flat_map(|s| s.networks.keys()) {
        networks.insert(val(net), map(vec![("external", Some(Value::Bool(true))), ("name", Some(val(net)))]));
    }
    let doc = map(vec![
        ("services", Some(Value::Mapping(services))),
        ("volumes", (!volumes.is_empty()).then_some(Value::Mapping(volumes))),
        ("networks", (!networks.is_empty()).then_some(Value::Mapping(networks))),
    ]);
    let names: Vec<&str> = all().flat_map(|s| s.environment.iter().map(String::as_str)).collect();
    let mut lines = vec![];
    if !names.is_empty() {
        lines.push(format!("Supply each ${{NAME}} from the environment or an .env file: {}.", names.join(", ")));
    }
    Ok(header(gateway, sidecars, &lines) + &serde_yaml_ng::to_string(&doc)?)
}

fn k8s_container(s: &Service, secret: &str, volume_name: &dyn Fn(&VolumeEntry) -> String) -> Value {
    let env = nonempty(&s.environment, |name| {
        map(vec![
            ("name", Some(val(name))),
            (
                "valueFrom",
                Some(map(vec![(
                    "secretKeyRef",
                    Some(map(vec![("name", Some(val(secret))), ("key", Some(val(name)))])),
                )])),
            ),
        ])
    });
    let probe = s.healthcheck.as_ref().map(|h| {
        let command: Vec<String> = match h.test.first().map(String::as_str) {
            Some("CMD-SHELL") => vec!["sh".into(), "-c".into(), h.test[1..].join(" ")],
            Some("CMD") => h.test[1..].to_vec(),
            _ => h.test.clone(),
        };
        map(vec![
            ("exec", Some(map(vec![("command", Some(seq(command.into_iter().map(val))))]))),
            ("periodSeconds", h.interval_seconds.map(|n| Value::Number(n.into()))),
            ("timeoutSeconds", h.timeout_seconds.map(|n| Value::Number(n.into()))),
            ("failureThreshold", h.retries.map(|n| Value::Number(n.into()))),
            ("initialDelaySeconds", h.start_period_seconds.map(|n| Value::Number(n.into()))),
        ])
    });
    let mounts = nonempty(&s.volumes, |v| {
        map(vec![
            ("name", Some(val(volume_name(v)))),
            ("mountPath", Some(val(&v.target))),
            ("readOnly", v.read_only.then_some(Value::Bool(true))),
        ])
    });
    let ports = nonempty(&s.ports, |p| {
        map(vec![
            ("containerPort", Some(Value::Number(p.target.into()))),
            ("protocol", Some(val(p.protocol.to_ascii_uppercase()))),
        ])
    });
    let some = |v: Value| v.as_mapping().is_some_and(|m| !m.is_empty()).then_some(v);
    let limits = map(vec![
        ("memory", s.memory_limit.map(|n| val(n.to_string()))),
        ("cpu", s.cpus.map(|c| val(format!("{}m", (c * 1000.0).round() as i64)))),
    ]);
    let requests = map(vec![("memory", s.memory_reservation.map(|n| val(n.to_string())))]);
    let resources = some(map(vec![("limits", some(limits)), ("requests", some(requests))]));
    let capabilities =
        some(map(vec![("add", nonempty(&s.cap_add, |c| val(c))), ("drop", nonempty(&s.cap_drop, |c| val(c)))]));
    let run_as = s.user.as_deref().and_then(|u| u.split(':').next()?.parse::<i64>().ok());
    let security = some(map(vec![
        ("privileged", s.privileged.then_some(Value::Bool(true))),
        ("capabilities", capabilities),
        ("runAsUser", run_as.map(|n| Value::Number(n.into()))),
    ]));
    map(vec![
        ("name", Some(val(k8s_name(&s.name)))),
        ("image", Some(val(&s.image))),
        ("command", s.entrypoint.as_ref().map(|v| seq(v.iter().map(val)))),
        ("args", s.command.as_ref().map(|v| seq(v.iter().map(val)))),
        ("workingDir", s.working_dir.clone().map(val)),
        ("env", env),
        ("ports", ports),
        ("volumeMounts", mounts),
        ("readinessProbe", probe.clone()),
        ("livenessProbe", probe),
        ("resources", resources),
        ("securityContext", security),
    ])
}

/// The gateway and its sidecars as Kubernetes manifests: a PersistentVolumeClaim for each named volume, a
/// Deployment of one pod holding every container, and a Service for the published ports. Printing only.
pub fn kubernetes(gateway: &Service, sidecars: &[Service]) -> anyhow::Result<String> {
    let app = k8s_name(&gateway.name);
    let secret = format!("{app}-env");
    let all: Vec<&Service> = std::iter::once(gateway).chain(sidecars).collect();
    let volume_name = |v: &VolumeEntry| match v.kind {
        VolumeKind::Volume => k8s_name(&v.source),
        VolumeKind::Bind => k8s_name(&format!("host{}", v.source)),
        VolumeKind::Tmpfs => k8s_name(&format!("tmp{}", v.target)),
    };
    let mut docs = vec![];
    let mut pod_volumes: BTreeMap<String, Value> = BTreeMap::new();
    for v in all.iter().flat_map(|s| &s.volumes) {
        let name = volume_name(v);
        if pod_volumes.contains_key(&name) {
            continue;
        }
        let source = match v.kind {
            VolumeKind::Volume => {
                docs.push(map(vec![
                    ("apiVersion", Some(val("v1"))),
                    ("kind", Some(val("PersistentVolumeClaim"))),
                    ("metadata", Some(map(vec![("name", Some(val(&name)))]))),
                    (
                        "spec",
                        Some(map(vec![
                            ("accessModes", Some(seq([val("ReadWriteOnce")]))),
                            (
                                "resources",
                                Some(map(vec![("requests", Some(map(vec![("storage", Some(val("10Gi")))])))])),
                            ),
                        ])),
                    ),
                ]));
                ("persistentVolumeClaim", map(vec![("claimName", Some(val(&name)))]))
            }
            VolumeKind::Bind => ("hostPath", map(vec![("path", Some(val(&v.source)))])),
            VolumeKind::Tmpfs => ("emptyDir", map(vec![("medium", Some(val("Memory")))])),
        };
        pod_volumes.insert(name.clone(), map(vec![("name", Some(val(&name))), (source.0, Some(source.1))]));
    }
    let host_aliases: Vec<Value> = gateway
        .extra_hosts
        .iter()
        .filter_map(|h| {
            let (host, ip) = h.split_once(':')?;
            (ip.parse::<std::net::IpAddr>().is_ok())
                .then(|| map(vec![("ip", Some(val(ip))), ("hostnames", Some(seq([val(host)])))]))
        })
        .collect();
    let selector = map(vec![("app.kubernetes.io/name", Some(val(&app)))]);
    let pod = map(vec![
        ("hostname", gateway.hostname.clone().map(|h| val(k8s_name(&h)))),
        ("hostAliases", (!host_aliases.is_empty()).then(|| seq(host_aliases))),
        ("containers", Some(seq(all.iter().map(|s| k8s_container(s, &secret, &volume_name))))),
        ("volumes", (!pod_volumes.is_empty()).then(|| seq(pod_volumes.into_values()))),
        ("terminationGracePeriodSeconds", gateway.stop_grace_seconds.map(|n| Value::Number(n.into()))),
    ]);
    docs.push(map(vec![
        ("apiVersion", Some(val("apps/v1"))),
        ("kind", Some(val("Deployment"))),
        ("metadata", Some(map(vec![("name", Some(val(&app))), ("labels", Some(selector.clone()))]))),
        (
            "spec",
            Some(map(vec![
                ("replicas", Some(Value::Number(1.into()))),
                ("strategy", Some(map(vec![("type", Some(val("Recreate")))]))),
                ("selector", Some(map(vec![("matchLabels", Some(selector.clone()))]))),
                (
                    "template",
                    Some(map(vec![
                        ("metadata", Some(map(vec![("labels", Some(selector.clone()))]))),
                        ("spec", Some(pod)),
                    ])),
                ),
            ])),
        ),
    ]));
    let ports: Vec<&PortEntry> = all.iter().flat_map(|s| &s.ports).filter(|p| p.published.is_some()).collect();
    if !ports.is_empty() {
        let ports = ports.iter().map(|p| {
            let port = p.published.unwrap_or(p.target);
            map(vec![
                ("name", Some(val(format!("{}-{port}", p.protocol)))),
                ("port", Some(Value::Number(port.into()))),
                ("targetPort", Some(Value::Number(p.target.into()))),
                ("protocol", Some(val(p.protocol.to_ascii_uppercase()))),
            ])
        });
        docs.push(map(vec![
            ("apiVersion", Some(val("v1"))),
            ("kind", Some(val("Service"))),
            ("metadata", Some(map(vec![("name", Some(val(&app)))]))),
            ("spec", Some(map(vec![("selector", Some(selector)), ("ports", Some(seq(ports)))]))),
        ]));
    }
    let names: Vec<&str> = all.iter().flat_map(|s| s.environment.iter().map(String::as_str)).collect();
    let mut lines = vec![
        "The Deployment runs one replica with the Recreate strategy: the gateway is one writer on one state.".into(),
    ];
    if !names.is_empty() {
        lines.push(format!(
            "Every variable comes from the Secret {secret}; make it with: kubectl create secret generic {secret} --from-env-file=FILE"
        ));
        lines.push(format!("FILE holds NAME=value lines for: {}.", names.join(", ")));
    }
    if all.iter().any(|s| s.volumes.iter().any(|v| v.kind == VolumeKind::Volume)) {
        lines.push("Each PersistentVolumeClaim asks for 10Gi; size it for your state.".into());
    }
    for s in &all {
        let missing: Vec<&str> = [
            (s.cpu_shares.is_some(), "cpu_shares"),
            (s.blkio_weight.is_some(), "blkio weight"),
            (s.healthcheck.as_ref().is_some_and(|h| h.start_interval_seconds.is_some()), "health check start_interval"),
        ]
        .into_iter()
        .filter_map(|(has, name)| has.then_some(name))
        .collect();
        if !missing.is_empty() {
            lines.push(format!(
                "Kubernetes has no equivalent for {}'s {}, so these manifests leave it out.",
                s.name,
                missing.join(", ")
            ));
        }
    }
    let mut out = header(gateway, sidecars, &lines);
    for doc in docs {
        out.push_str("---\n");
        out.push_str(&serde_yaml_ng::to_string(&doc)?);
    }
    Ok(out)
}

/// A Compose file as update --spec reads it: the gateway, its sidecars, and the environment values written out in
/// the file itself rather than as a placeholder.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ComposeSpec {
    pub gateway: Service,
    pub sidecars: Vec<Service>,
    /// For each container by name, the variables the file gives a value of its own.
    pub literal_env: BTreeMap<String, BTreeMap<String, String>>,
}

const SERVICE_KEYS: &[&str] = &[
    "container_name",
    "image",
    "entrypoint",
    "command",
    "hostname",
    "user",
    "working_dir",
    "environment",
    "volumes",
    "ports",
    "network_mode",
    "networks",
    "extra_hosts",
    "healthcheck",
    "restart",
    "stop_signal",
    "stop_grace_period",
    "mem_limit",
    "mem_reservation",
    "cpus",
    "cpu_shares",
    "blkio_config",
    "shm_size",
    "init",
    "privileged",
    "cap_add",
    "cap_drop",
    "devices",
    "security_opt",
    "labels",
];

fn key_list(m: &Mapping) -> Vec<String> {
    m.keys().map(|k| k.as_str().map_or_else(|| format!("{k:?}"), str::to_string)).collect()
}

fn refuse_unknown(m: &Mapping, allowed: &[&str], place: &str) -> anyhow::Result<()> {
    let unknown: Vec<String> = key_list(m).into_iter().filter(|k| !allowed.contains(&k.as_str())).collect();
    if !unknown.is_empty() {
        anyhow::bail!(
            "{place} has {} nucleoctl does not apply: {}",
            if unknown.len() == 1 { "a key" } else { "keys" },
            unknown.join(", ")
        );
    }
    Ok(())
}

fn text(v: &Value, what: &str) -> anyhow::Result<String> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        Value::Bool(b) => Ok(b.to_string()),
        _ => anyhow::bail!("{what} must be a single value"),
    }
}

fn list(v: &Value, what: &str) -> anyhow::Result<Vec<String>> {
    match v {
        Value::Sequence(items) => items.iter().map(|i| text(i, what)).collect(),
        Value::String(s) => Ok(vec![s.clone()]),
        _ => anyhow::bail!("{what} must be a list"),
    }
}

fn int(v: &Value, what: &str) -> anyhow::Result<i64> {
    match v {
        Value::Number(n) => n.as_i64().ok_or_else(|| anyhow::anyhow!("{what} must be a whole number")),
        Value::String(s) => bytes(s).ok_or_else(|| anyhow::anyhow!("{what} {s:?} is not a number nucleoctl reads")),
        _ => anyhow::bail!("{what} must be a number"),
    }
}

/// A size as Compose writes it: a number of bytes, or one with a b, k, m or g suffix.
fn bytes(s: &str) -> Option<i64> {
    let s = s.trim().to_ascii_lowercase();
    let (digits, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: i64 = digits.parse().ok()?;
    let factor = match unit.trim_end_matches('b') {
        "" => 1,
        "k" => 1 << 10,
        "m" => 1 << 20,
        "g" => 1 << 30,
        _ => return None,
    };
    n.checked_mul(factor)
}

/// A duration as Compose writes it, such as 30s, 1m30s or 2000ms, in whole seconds.
pub fn duration_seconds(s: &str) -> Option<i64> {
    let s = s.trim();
    if let Ok(n) = s.parse::<i64>() {
        return Some(n);
    }
    let (mut total_ms, mut digits) = (0i64, String::new());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let n: i64 = digits.parse().ok()?;
        digits.clear();
        let per = match c {
            'm' if chars.peek() == Some(&'s') => {
                chars.next();
                1
            }
            'h' => 3_600_000,
            'm' => 60_000,
            's' => 1_000,
            _ => return None,
        };
        total_ms += n * per;
    }
    if !digits.is_empty() || total_ms % 1000 != 0 {
        return None;
    }
    Some(total_ms / 1000)
}

fn seconds_of(v: &Value, what: &str) -> anyhow::Result<i64> {
    match v {
        Value::Number(n) => n.as_i64().ok_or_else(|| anyhow::anyhow!("{what} must be whole seconds")),
        Value::String(s) => {
            duration_seconds(s).ok_or_else(|| anyhow::anyhow!("{what} {s:?} is not a duration in whole seconds"))
        }
        _ => anyhow::bail!("{what} must be a duration"),
    }
}

fn flag(v: &Value, what: &str) -> anyhow::Result<bool> {
    v.as_bool().ok_or_else(|| anyhow::anyhow!("{what} must be true or false"))
}

fn parse_service(key: &str, v: &Value, literal: &mut BTreeMap<String, String>) -> anyhow::Result<Service> {
    let place = format!("service {key}");
    let m = v.as_mapping().ok_or_else(|| anyhow::anyhow!("{place} must be a mapping"))?;
    refuse_unknown(m, SERVICE_KEYS, &place)?;
    let get = |k: &str| m.get(k);
    let what = |k: &str| format!("{place}'s {k}");
    let one = |k: &str| get(k).map(|v| text(v, &what(k))).transpose();
    let mut s = Service { name: one("container_name")?.unwrap_or_else(|| key.to_string()), ..Default::default() };
    s.image = one("image")?.ok_or_else(|| anyhow::anyhow!("{place} names no image"))?;
    s.entrypoint = get("entrypoint").map(|v| list(v, &what("entrypoint"))).transpose()?;
    s.command = get("command").map(|v| list(v, &what("command"))).transpose()?;
    s.hostname = one("hostname")?;
    s.user = one("user")?;
    s.working_dir = one("working_dir")?;
    s.stop_signal = one("stop_signal")?;
    s.restart = one("restart")?;
    s.stop_grace_seconds = get("stop_grace_period").map(|v| seconds_of(v, &what("stop_grace_period"))).transpose()?;
    s.memory_limit = get("mem_limit").map(|v| int(v, &what("mem_limit"))).transpose()?;
    s.memory_reservation = get("mem_reservation").map(|v| int(v, &what("mem_reservation"))).transpose()?;
    s.cpu_shares = get("cpu_shares").map(|v| int(v, &what("cpu_shares"))).transpose()?;
    s.shm_size = get("shm_size").map(|v| int(v, &what("shm_size"))).transpose()?;
    s.cpus = match get("cpus") {
        None => None,
        Some(Value::Number(n)) => Some(n.as_f64().ok_or_else(|| anyhow::anyhow!("{} must be a number", what("cpus")))?),
        Some(Value::String(t)) => Some(t.parse().map_err(|_| anyhow::anyhow!("{} must be a number", what("cpus")))?),
        Some(_) => anyhow::bail!("{} must be a number", what("cpus")),
    };
    s.init = get("init").map(|v| flag(v, &what("init"))).transpose()?;
    s.privileged = get("privileged").map(|v| flag(v, &what("privileged"))).transpose()?.unwrap_or(false);
    s.extra_hosts = get("extra_hosts").map(|v| list(v, &what("extra_hosts"))).transpose()?.unwrap_or_default();
    s.cap_add = get("cap_add").map(|v| list(v, &what("cap_add"))).transpose()?.unwrap_or_default();
    s.cap_drop = get("cap_drop").map(|v| list(v, &what("cap_drop"))).transpose()?.unwrap_or_default();
    s.devices = get("devices").map(|v| list(v, &what("devices"))).transpose()?.unwrap_or_default();
    s.security_opt = get("security_opt").map(|v| list(v, &what("security_opt"))).transpose()?.unwrap_or_default();
    if let Some(v) = get("blkio_config") {
        let b = v.as_mapping().ok_or_else(|| anyhow::anyhow!("{} must be a mapping", what("blkio_config")))?;
        refuse_unknown(b, &["weight"], &what("blkio_config"))?;
        s.blkio_weight = match b.get("weight") {
            None => None,
            Some(w) => Some(
                u16::try_from(int(w, &what("blkio_config.weight"))?)
                    .map_err(|_| anyhow::anyhow!("{} is out of range", what("blkio_config.weight")))?,
            ),
        };
    }
    if let Some(v) = get("labels") {
        let l = v.as_mapping().ok_or_else(|| anyhow::anyhow!("{} must be a mapping", what("labels")))?;
        for (k, v) in l {
            s.labels.insert(text(k, &what("labels"))?, text(v, &what("labels"))?);
        }
    }
    if let Some(v) = get("environment") {
        let mut entries: Vec<(String, Option<String>)> = vec![];
        match v {
            Value::Mapping(e) => {
                for (k, v) in e {
                    let value = if v.is_null() { None } else { Some(text(v, &what("environment"))?) };
                    entries.push((text(k, &what("environment"))?, value));
                }
            }
            Value::Sequence(e) => {
                for i in e {
                    let line = text(i, &what("environment"))?;
                    match line.split_once('=') {
                        Some((n, v)) => entries.push((n.into(), Some(v.into()))),
                        None => entries.push((line, None)),
                    }
                }
            }
            _ => anyhow::bail!("{} must be a mapping or a list", what("environment")),
        }
        for (name, value) in entries {
            if !crate::update::is_env_name(&name) {
                anyhow::bail!("{place} sets {name:?}, which is not a variable name");
            }
            let placeholder = format!("${{{name}}}");
            match value {
                Some(v) if v == placeholder => {}
                Some(v) if v.contains('$') => {
                    anyhow::bail!("{place}'s {name} is {v:?}; nucleoctl reads only a value of its own or {placeholder}")
                }
                Some(v) => {
                    literal.insert(name.clone(), v);
                }
                None => {}
            }
            s.environment.push(name);
        }
    }
    if let Some(v) = get("volumes") {
        for item in v.as_sequence().ok_or_else(|| anyhow::anyhow!("{} must be a list", what("volumes")))? {
            let e = item.as_mapping().ok_or_else(|| {
                anyhow::anyhow!("{} entries must be mappings with type, source and target", what("volumes"))
            })?;
            refuse_unknown(e, &["type", "source", "target", "read_only"], &what("volumes"))?;
            let field = |k: &str| e.get(k).map(|t| text(t, k)).transpose();
            let kind = match field("type")?.as_deref() {
                Some("volume") => VolumeKind::Volume,
                Some("bind") => VolumeKind::Bind,
                Some("tmpfs") => VolumeKind::Tmpfs,
                other => anyhow::bail!(
                    "{} has a mount of type {other:?}; nucleoctl applies volume, bind and tmpfs",
                    what("volumes")
                ),
            };
            s.volumes.push(VolumeEntry {
                kind,
                source: field("source")?.unwrap_or_default(),
                target: field("target")?
                    .ok_or_else(|| anyhow::anyhow!("{} has a mount with no target", what("volumes")))?,
                read_only: match e.get("read_only") {
                    None => false,
                    Some(b) => flag(b, &what("volumes read_only"))?,
                },
            });
        }
    }
    if let Some(v) = get("ports") {
        for item in v.as_sequence().ok_or_else(|| anyhow::anyhow!("{} must be a list", what("ports")))? {
            let e = item.as_mapping().ok_or_else(|| {
                anyhow::anyhow!(
                    "{} entries must be mappings with target, published, host_ip and protocol",
                    what("ports")
                )
            })?;
            refuse_unknown(e, &["target", "published", "host_ip", "protocol"], &what("ports"))?;
            let port = |k: &str| -> anyhow::Result<Option<u16>> {
                match e.get(k) {
                    None => Ok(None),
                    Some(p) => Ok(Some(
                        u16::try_from(int(p, k)?)
                            .map_err(|_| anyhow::anyhow!("{} {k} is out of range", what("ports")))?,
                    )),
                }
            };
            s.ports.push(PortEntry {
                target: port("target")?
                    .ok_or_else(|| anyhow::anyhow!("{} has a port with no target", what("ports")))?,
                published: port("published")?,
                host_ip: e.get("host_ip").map(|t| text(t, "host_ip")).transpose()?,
                protocol: e.get("protocol").map(|t| text(t, "protocol")).transpose()?.unwrap_or_else(|| "tcp".into()),
            });
        }
        s.ports.sort_by_key(|p| (p.target, p.published));
    }
    match one("network_mode")?.as_deref() {
        None => {}
        Some("service:gateway") => s.shares_gateway_network = true,
        Some(m @ ("host" | "none")) => s.network_mode = Some(m.into()),
        Some(other) => anyhow::bail!(
            "{place}'s network_mode {other:?} is not one nucleoctl applies; use service:gateway, host or none"
        ),
    }
    if let Some(v) = get("networks") {
        match v {
            Value::Mapping(n) => {
                for (k, v) in n {
                    let aliases = match v {
                        Value::Null => vec![],
                        Value::Mapping(e) => {
                            refuse_unknown(e, &["aliases"], &what("networks"))?;
                            e.get("aliases").map(|a| list(a, "aliases")).transpose()?.unwrap_or_default()
                        }
                        _ => anyhow::bail!("{} entries must be mappings", what("networks")),
                    };
                    s.networks.insert(text(k, &what("networks"))?, aliases);
                }
            }
            Value::Sequence(n) => {
                for k in n {
                    s.networks.insert(text(k, &what("networks"))?, vec![]);
                }
            }
            _ => anyhow::bail!("{} must be a mapping or a list", what("networks")),
        }
    }
    if let Some(v) = get("healthcheck") {
        let h = v.as_mapping().ok_or_else(|| anyhow::anyhow!("{} must be a mapping", what("healthcheck")))?;
        refuse_unknown(
            h,
            &["test", "interval", "timeout", "retries", "start_period", "start_interval"],
            &what("healthcheck"),
        )?;
        let secs = |k: &str| h.get(k).map(|d| seconds_of(d, &format!("{}.{k}", what("healthcheck")))).transpose();
        s.healthcheck = Some(Health {
            test: h
                .get("test")
                .map(|t| list(t, "test"))
                .transpose()?
                .ok_or_else(|| anyhow::anyhow!("{} has no test", what("healthcheck")))?,
            interval_seconds: secs("interval")?,
            timeout_seconds: secs("timeout")?,
            retries: h.get("retries").map(|r| int(r, "retries")).transpose()?,
            start_period_seconds: secs("start_period")?,
            start_interval_seconds: secs("start_interval")?,
        });
    }
    if s.shares_gateway_network && (!s.networks.is_empty() || !s.ports.is_empty()) {
        anyhow::bail!("{place} runs in the gateway's network, so it takes no networks or ports of its own");
    }
    Ok(s)
}

/// Reads a Compose file in the format nucleoctl spec writes. A key nucleoctl does not apply is refused by name,
/// never ignored, and every service but the gateway must run in the gateway's network.
pub fn parse_compose(yaml: &str) -> anyhow::Result<ComposeSpec> {
    let doc: Value = serde_yaml_ng::from_str(yaml).map_err(|e| anyhow::anyhow!("the file is not YAML: {e}"))?;
    let top = doc.as_mapping().ok_or_else(|| anyhow::anyhow!("the file must be a Compose mapping"))?;
    refuse_unknown(top, &["services", "volumes", "networks"], "the file")?;
    for section in ["volumes", "networks"] {
        if let Some(Value::Mapping(entries)) = top.get(section) {
            for (k, v) in entries {
                let name = text(k, section)?;
                let e = v.as_mapping().ok_or_else(|| anyhow::anyhow!("{section} {name} must be a mapping"))?;
                refuse_unknown(e, &["external", "name"], &format!("{section} {name}"))?;
                if e.get("external").and_then(Value::as_bool) != Some(true) {
                    anyhow::bail!("{section} {name} must be external: nucleoctl uses the existing ones and makes none");
                }
            }
        }
    }
    let services =
        top.get("services").and_then(Value::as_mapping).ok_or_else(|| anyhow::anyhow!("the file has no services"))?;
    let mut spec = ComposeSpec::default();
    let mut found_gateway = false;
    for (k, v) in services {
        let key = text(k, "service name")?;
        let mut literal = BTreeMap::new();
        let service = parse_service(&key, v, &mut literal)?;
        if !literal.is_empty() {
            spec.literal_env.insert(service.name.clone(), literal);
        }
        if key == "gateway" {
            if service.shares_gateway_network {
                anyhow::bail!("the gateway service cannot run in its own network");
            }
            spec.gateway = service;
            found_gateway = true;
        } else if service.shares_gateway_network {
            spec.sidecars.push(service);
        } else {
            anyhow::bail!(
                "service {key} must set network_mode: service:gateway; nucleoctl manages only containers in the gateway's network"
            );
        }
    }
    if !found_gateway {
        anyhow::bail!("the file has no gateway service");
    }
    Ok(spec)
}

/// The settings that differ between a running container and its definition in a file, by the name the file uses.
/// The environment and the image are compared elsewhere, and nucleoctl's own labels are its to set.
pub fn differences(running: &Service, desired: &Service) -> Vec<&'static str> {
    let own = |l: &BTreeMap<String, String>| -> BTreeMap<String, String> {
        l.iter().filter(|(k, _)| !k.starts_with("nucleoctl.")).map(|(k, v)| (k.clone(), v.clone())).collect()
    };
    let mut out = vec![];
    macro_rules! compare {
        ($($field:ident => $name:literal),* $(,)?) => { $( if running.$field != desired.$field { out.push($name); } )* };
    }
    compare!(
        entrypoint => "entrypoint", command => "command", hostname => "hostname", user => "user",
        working_dir => "working_dir", volumes => "volumes", ports => "ports", networks => "networks",
        network_mode => "network_mode", extra_hosts => "extra_hosts", healthcheck => "healthcheck",
        restart => "restart", stop_signal => "stop_signal", stop_grace_seconds => "stop_grace_period",
        memory_limit => "mem_limit", memory_reservation => "mem_reservation", cpus => "cpus",
        cpu_shares => "cpu_shares", blkio_weight => "blkio_config", shm_size => "shm_size", init => "init",
        privileged => "privileged", cap_add => "cap_add", cap_drop => "cap_drop", devices => "devices",
        security_opt => "security_opt",
    );
    if own(&running.labels) != own(&desired.labels) {
        out.push("labels");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gateway() -> Service {
        Service {
            name: "nucleo-gateway".into(),
            image: "ghcr.io/example/nucleo-gateway:1.2.3".into(),
            command: Some(vec!["node".into(), "dist/index.js".into(), "gateway".into()]),
            environment: vec!["OPENAI_API_KEY".into(), "OPENCLAW_GATEWAY_TOKEN".into()],
            volumes: vec![
                VolumeEntry {
                    kind: VolumeKind::Volume,
                    source: "nucleo_state".into(),
                    target: "/srv/app/.openclaw".into(),
                    read_only: false,
                },
                VolumeEntry {
                    kind: VolumeKind::Bind,
                    source: "/srv/tools".into(),
                    target: "/tools".into(),
                    read_only: true,
                },
            ],
            ports: vec![PortEntry {
                host_ip: Some("127.0.0.1".into()),
                published: Some(18789),
                target: 18789,
                protocol: "tcp".into(),
            }],
            networks: BTreeMap::from([("home".into(), vec!["gateway".into()])]),
            healthcheck: Some(Health {
                test: vec!["CMD-SHELL".into(), "curl -fs http://127.0.0.1:18789/healthz".into()],
                interval_seconds: Some(30),
                timeout_seconds: Some(5),
                retries: Some(3),
                start_period_seconds: Some(1200),
                start_interval_seconds: None,
            }),
            restart: Some("unless-stopped".into()),
            memory_limit: Some(4 << 30),
            stop_grace_seconds: Some(90),
            unexpressed: vec!["ulimits".into()],
            ..Default::default()
        }
    }

    fn proxy() -> Service {
        Service {
            name: "nucleo-docker-proxy".into(),
            image: "example/socket-proxy:1".into(),
            environment: vec!["CONTAINERS".into()],
            volumes: vec![VolumeEntry {
                kind: VolumeKind::Bind,
                source: "/var/run/docker.sock".into(),
                target: "/var/run/docker.sock".into(),
                read_only: true,
            }],
            shares_gateway_network: true,
            restart: Some("unless-stopped".into()),
            ..Default::default()
        }
    }

    #[test]
    fn writes_compose_with_variables_named_and_sidecars_in_the_gateway_network() {
        let out = compose(&gateway(), &[proxy()]).unwrap();
        let doc: Value = serde_yaml_ng::from_str(&out).unwrap();
        let gw = &doc["services"]["gateway"];
        assert_eq!(gw["image"], val("ghcr.io/example/nucleo-gateway:1.2.3"));
        assert_eq!(gw["environment"]["OPENAI_API_KEY"], val("${OPENAI_API_KEY}"));
        assert_eq!(gw["healthcheck"]["start_period"], val("1200s"));
        assert_eq!(gw["networks"]["home"]["aliases"][0], val("gateway"));
        assert_eq!(doc["services"]["nucleo-docker-proxy"]["network_mode"], val("service:gateway"));
        assert!(doc["services"]["nucleo-docker-proxy"].get("networks").is_none());
        assert_eq!(doc["volumes"]["nucleo_state"]["external"], Value::Bool(true));
        assert_eq!(doc["networks"]["home"]["name"], val("home"));
        assert!(out.contains("# nucleo-gateway also has settings this file does not write: ulimits"), "{out}");
    }

    #[test]
    fn writes_kubernetes_with_one_pod_secret_references_and_no_values() {
        let out = kubernetes(&gateway(), &[proxy()]).unwrap();
        let docs: Vec<Value> = out.split("---\n").skip(1).map(|d| serde_yaml_ng::from_str(d).unwrap()).collect();
        let kinds: Vec<&str> = docs.iter().map(|d| d["kind"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["PersistentVolumeClaim", "Deployment", "Service"]);
        let deploy = &docs[1];
        assert_eq!(deploy["spec"]["replicas"], Value::Number(1.into()));
        assert_eq!(deploy["spec"]["strategy"]["type"], val("Recreate"));
        let containers = deploy["spec"]["template"]["spec"]["containers"].as_sequence().unwrap();
        assert_eq!(containers.len(), 2, "the sidecar shares the pod's network");
        let env = &containers[0]["env"][0];
        assert_eq!(env["name"], val("OPENAI_API_KEY"));
        assert_eq!(env["valueFrom"]["secretKeyRef"]["name"], val("nucleo-gateway-env"));
        assert_eq!(containers[0]["args"][2], val("gateway"));
        assert_eq!(containers[0]["livenessProbe"]["exec"]["command"][0], val("sh"));
        assert_eq!(containers[0]["resources"]["limits"]["memory"], val((4i64 << 30).to_string()));
        assert_eq!(docs[2]["spec"]["ports"][0]["port"], Value::Number(18789.into()));
        assert!(out.contains("kubectl create secret generic nucleo-gateway-env --from-env-file=FILE"), "{out}");
    }

    #[test]
    fn writes_cpu_and_io_weights_and_the_start_interval_and_kubernetes_names_what_it_cannot() {
        let mut gw = gateway();
        gw.cpu_shares = Some(8192);
        gw.blkio_weight = Some(1000);
        gw.healthcheck.as_mut().unwrap().start_interval_seconds = Some(15);
        let doc: Value = serde_yaml_ng::from_str(&compose(&gw, &[]).unwrap()).unwrap();
        let g = &doc["services"]["gateway"];
        assert_eq!(g["cpu_shares"], Value::Number(8192.into()));
        assert_eq!(g["blkio_config"]["weight"], Value::Number(1000.into()));
        assert_eq!(g["healthcheck"]["start_interval"], val("15s"));
        let k8s = kubernetes(&gw, &[]).unwrap();
        assert!(
            k8s.contains("no equivalent for nucleo-gateway's cpu_shares, blkio weight, health check start_interval"),
            "{k8s}"
        );
    }

    #[test]
    fn a_written_compose_file_reads_back_to_the_same_definitions() {
        let (gw, proxy) = (gateway(), proxy());
        let spec = parse_compose(&compose(&gw, std::slice::from_ref(&proxy)).unwrap()).unwrap();
        let strip = |s: &Service| Service { unexpressed: vec![], ..s.clone() };
        assert_eq!(spec.gateway, strip(&gw));
        assert_eq!(spec.sidecars, vec![strip(&proxy)]);
        assert!(spec.literal_env.is_empty(), "a written file holds no value");
        assert!(differences(&gw, &spec.gateway).is_empty());
    }

    #[test]
    fn reads_values_of_its_own_and_refuses_what_it_does_not_apply() {
        let base = "services:\n  gateway:\n    image: example/gw:1\n";
        let spec = parse_compose(&format!(
            "{base}    environment:\n      LOG_LEVEL: debug\n      API_KEY: ${{API_KEY}}\n    ports:\n    - target: 80\n      published: '8080'\n"
        ))
        .unwrap();
        assert_eq!(spec.literal_env["gateway"]["LOG_LEVEL"], "debug");
        assert!(!spec.literal_env["gateway"].contains_key("API_KEY"));
        assert_eq!(spec.gateway.environment, ["LOG_LEVEL", "API_KEY"]);
        assert_eq!(spec.gateway.ports[0].published, Some(8080));
        let err = |extra: &str| parse_compose(&format!("{base}{extra}")).unwrap_err().to_string();
        assert!(
            err("    deploy: {}\n").contains("a key nucleoctl does not apply: deploy"),
            "{}",
            err("    deploy: {}\n")
        );
        assert!(err("    environment:\n      A: ${A:-x}\n").contains("nucleoctl reads only a value of its own"));
        assert!(err("  tool:\n    image: example/tool:1\n").contains("must set network_mode: service:gateway"));
        let none = parse_compose("services:\n  tool:\n    image: x\n    network_mode: service:gateway\n").unwrap_err();
        assert!(none.to_string().contains("no gateway service"));
        assert_eq!(duration_seconds("1m30s"), Some(90));
        assert_eq!(duration_seconds("2000ms"), Some(2));
        assert_eq!(duration_seconds("1500ms"), None);
    }

    #[test]
    fn names_each_setting_a_file_changes() {
        let mut changed = gateway();
        changed.memory_limit = Some(1 << 30);
        changed.ports[0].published = Some(18790);
        changed.labels.insert("nucleoctl.channel".into(), "dev".into());
        assert_eq!(differences(&gateway(), &changed), ["ports", "mem_limit"]);
    }

    #[test]
    fn names_follow_each_format() {
        assert_eq!(k8s_name("Nucleo_Gateway.1"), "nucleo-gateway-1");
        assert_eq!(service_key("a b/c"), "a-b-c");
    }
}
