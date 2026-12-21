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
    fn names_follow_each_format() {
        assert_eq!(k8s_name("Nucleo_Gateway.1"), "nucleo-gateway-1");
        assert_eq!(service_key("a b/c"), "a-b-c");
    }
}
