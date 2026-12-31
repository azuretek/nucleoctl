//! Whether a gateway is ready, as the gateway itself says on `/readyz`, rather than only alive.
//!
//! The image's Docker health check asks `/healthz`, which answers as soon as the gateway listens, and it runs every
//! few minutes. `/readyz` stays `503` until startup has finished: the state and agent databases are open, plugins
//! are loaded, chat can be sent and every channel account has connected or is still inside its connect grace. A
//! release that listens and then never finishes starting passes the first check and fails this one.
//!
//! The probe runs inside the container with the gateway's own Node, so it reaches the gateway on loopback whatever
//! the container publishes. It asks on the port the gateway's live lock records, as the image's health check does,
//! then `OPENCLAW_GATEWAY_PORT`, then the container port the runtime publishes, then the gateway's default; and it
//! asks again over TLS when the plaintext connection is cut, which is what a TLS listener does to it. A local direct
//! request gets the gateway's details, so a gateway that is not ready says which part is failing.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};

use crate::runtime::{ContainerDetail, Runtime};

/// How often a wait or a soak looks at the container and asks `/readyz`.
const POLL: Duration = if cfg!(test) { Duration::from_millis(5) } else { Duration::from_secs(2) };
/// How long one probe may take; a probe that hangs counts as not ready.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// The port a gateway listens on when nothing says otherwise.
const DEFAULT_PORT: u16 = 18789;
/// How many probes in a row must miss before a soak fails, so one slow answer is not a rollback.
const SOAK_MISSES: u32 = 2;
pub const DEFAULT_SOAK_SECS: u64 = 30;

/// Asks `/readyz` and prints what came back as JSON: the port asked, and the status and body, or the error. The lock
/// folder is found the way the gateway finds it, as `LOCKS_SCRIPT` in `update.rs` does, and a lock counts only while
/// the process that wrote it is alive. The certificate is not checked over TLS: the request goes to the gateway's
/// own loopback listener inside its container, and only reads whether it is ready.
const READY_SCRIPT: &str = r#"const fs=require("fs"),path=require("path"),os=require("os"),http=require("http"),https=require("https");
const s=(process.env.OPENCLAW_STATE_DIR||"").trim();
const state=s?path.resolve(s.replace(/^~(?=$|[\\/])/,os.homedir())):path.join(os.homedir(),".openclaw");
const dir=path.join(state,"tmp","openclaw-"+process.getuid());
function lockPort(){let best=null;let names=[];try{names=fs.readdirSync(dir).filter(n=>n.endsWith(".lock"))}catch{}
for(const n of names){try{const j=JSON.parse(fs.readFileSync(path.join(dir,n),"utf8"));
if(!Number.isInteger(j.port)||!Number.isInteger(j.pid))continue;
try{process.kill(j.pid,0)}catch(e){if(e.code!=="EPERM")continue}
const t=Date.parse(j.createdAt||"")||0;if(!best||t>best.t)best={port:j.port,t}}catch{}}
return best?best.port:null}
const env=Number.parseInt(process.env.OPENCLAW_GATEWAY_PORT||"",10);
const port=lockPort()??(env>0?env:Number(process.argv[1]));
function ask(mod,extra){return new Promise(done=>{const q=mod.get({host:"127.0.0.1",port,path:"/readyz",timeout:3000,...extra},res=>{
let body="";res.setEncoding("utf8");res.on("data",d=>{if(body.length<4000)body+=d});res.on("end",()=>done({status:res.statusCode,body}))});
q.on("timeout",()=>q.destroy(Object.assign(new Error("timed out"),{code:"ETIMEDOUT"})));
q.on("error",e=>done({error:String(e.code||e.message)}))})}
(async()=>{let r=await ask(http,{});
if(r.error&&r.error!=="ECONNREFUSED"&&r.error!=="ETIMEDOUT"){const t=await ask(https,{rejectUnauthorized:false});if(!t.error)r=t}
process.stdout.write(JSON.stringify({port,...r}))})();"#;

/// Which channel failures a gateway may report and still be admitted.
#[derive(Debug, Clone, PartialEq)]
pub enum Gate {
    /// Every channel must be up, except those already failing on the gateway that ran before the update: a channel
    /// that was down before is not the new release's doing.
    Channels(BTreeSet<String>),
    /// Only the core must be ready (startup, databases, plugins, chat); channels are reported, never held against
    /// it. A rollback goes back to the release that ran before, and a channel that is down is no reason to leave it.
    Core,
}

/// What one `/readyz` probe found.
#[derive(Debug, Clone, PartialEq)]
enum Probe {
    Ready,
    /// The release answers `/readyz` with 404: it has no readiness probe, so the Docker health check decides.
    Absent,
    NotReady(String),
}

#[derive(Debug, serde::Deserialize)]
struct Answer {
    port: Option<serde_json::Value>,
    status: Option<u16>,
    body: Option<String>,
    error: Option<String>,
}

async fn probe<R: Runtime>(runtime: &R, detail: &ContainerDetail, gate: &Gate) -> Probe {
    let fallback = detail.port.as_ref().map_or(DEFAULT_PORT, |p| p.container_port).to_string();
    let command = ["node".to_string(), "-e".into(), READY_SCRIPT.into(), fallback];
    let run = match tokio::time::timeout(PROBE_TIMEOUT, runtime.exec(&detail.name, &command, &[])).await {
        Err(_) => return Probe::NotReady(format!("/readyz did not answer within {} seconds", PROBE_TIMEOUT.as_secs())),
        Ok(Err(err)) => return Probe::NotReady(format!("could not ask /readyz: {err:#}")),
        Ok(Ok(run)) => run,
    };
    let Ok(answer) = serde_json::from_str::<Answer>(run.stdout.trim()) else {
        let said = [run.stderr.trim(), run.stdout.trim()].into_iter().find(|s| !s.is_empty()).unwrap_or("nothing");
        return Probe::NotReady(format!("could not ask /readyz (exit {}): {}", run.code, clip(said)));
    };
    let port = answer.port.map(|p| p.to_string()).unwrap_or_else(|| "unknown".into());
    judge(&port, answer.status, answer.body.as_deref(), answer.error.as_deref(), gate)
}

/// Whether one answer admits the gateway under `gate`.
fn judge(port: &str, status: Option<u16>, body: Option<&str>, error: Option<&str>, gate: &Gate) -> Probe {
    match status {
        Some(200) => Probe::Ready,
        Some(404) => Probe::Absent,
        Some(status) => {
            let detail: serde_json::Value = body.and_then(|b| serde_json::from_str(b).ok()).unwrap_or_default();
            let failing: Vec<String> = detail["failing"]
                .as_array()
                .map(|a| a.iter().filter_map(|f| f.as_str().map(String::from)).collect())
                .unwrap_or_default();
            if detail["coreReady"] == true {
                let admitted = match gate {
                    Gate::Core => true,
                    Gate::Channels(before) => failing.iter().all(|f| before.contains(f)),
                };
                if admitted {
                    return Probe::Ready;
                }
            }
            let what = if failing.is_empty() { clip(body.unwrap_or("").trim()) } else { failing.join(", ") };
            Probe::NotReady(format!("/readyz on port {port} answered {status}: {what}"))
        }
        None => Probe::NotReady(format!("nothing answered /readyz on port {port} ({})", error.unwrap_or("no answer"))),
    }
}

fn clip(text: &str) -> String {
    text.chars().take(300).collect()
}

/// The channels a running gateway reports failing while its core is ready, so an update does not hold the new
/// release on them. A gateway that is not running, not core ready, or that does not answer gives no evidence that
/// its channels worked, so the new release is held only on its core.
pub async fn baseline<R: Runtime>(runtime: &R, name: &str) -> Gate {
    let Ok(Some(detail)) = runtime.container(name).await else { return Gate::Core };
    if detail.state != "running" {
        return Gate::Core;
    }
    let fallback = detail.port.as_ref().map_or(DEFAULT_PORT, |p| p.container_port).to_string();
    let command = ["node".to_string(), "-e".into(), READY_SCRIPT.into(), fallback];
    let Ok(Ok(run)) = tokio::time::timeout(PROBE_TIMEOUT, runtime.exec(name, &command, &[])).await else {
        return Gate::Core;
    };
    let Ok(answer) = serde_json::from_str::<Answer>(run.stdout.trim()) else { return Gate::Core };
    match answer.status {
        Some(200) => Gate::Channels(BTreeSet::new()),
        Some(_) => {
            let detail: serde_json::Value =
                answer.body.as_deref().and_then(|b| serde_json::from_str(b).ok()).unwrap_or_default();
            if detail["coreReady"] != true {
                return Gate::Core;
            }
            let failing = detail["failing"].as_array().into_iter().flatten().filter_map(|f| f.as_str());
            Gate::Channels(failing.map(String::from).collect())
        }
        None => Gate::Core,
    }
}

/// Whether a gateway is up: running, and healthy or without a health check, or still `starting` by Docker's health
/// check while its core says it is ready. Docker's check can say `starting` for a whole interval after an update or
/// rollback admitted the gateway on `/readyz`, and a gateway that is ready then is not down.
pub async fn is_up<R: Runtime>(runtime: &R, detail: &ContainerDetail) -> bool {
    detail.state == "running"
        && match detail.health.as_deref() {
            None | Some("healthy") => true,
            Some("starting") => core_ready(runtime, detail).await,
            Some(_) => false,
        }
}

/// Whether a running gateway's core answers `/readyz` as ready, for a caller that only reports it.
pub async fn core_ready<R: Runtime>(runtime: &R, detail: &ContainerDetail) -> bool {
    probe(runtime, detail, &Gate::Core).await == Probe::Ready
}

/// Fails at once when the container stopped or Docker calls it unhealthy, naming the check.
fn still_up(detail: &ContainerDetail) -> anyhow::Result<()> {
    let name = &detail.name;
    match (detail.state.as_str(), detail.health.as_deref()) {
        ("running", Some("unhealthy")) => bail!("{name} failed its Docker health check (unhealthy)"),
        ("running", _) => Ok(()),
        (state, _) => bail!("{name} stopped ({state})"),
    }
}

/// Waits for `name` to answer `/readyz` with ready under `gate`, within `deadline`. A Docker status of `starting`
/// does not hold it: a release is admitted as soon as it is ready.
pub async fn wait_ready<R: Runtime>(runtime: &R, name: &str, deadline: Duration, gate: &Gate) -> anyhow::Result<()> {
    let start = Instant::now();
    let mut last;
    loop {
        let detail = runtime.container(name).await?.ok_or_else(|| anyhow!("the container {name} disappeared"))?;
        still_up(&detail).map_err(|err| anyhow!("{err:#} while starting"))?;
        match probe(runtime, &detail, gate).await {
            Probe::Ready => return Ok(()),
            Probe::Absent if matches!(detail.health.as_deref(), Some("healthy") | None) => return Ok(()),
            Probe::Absent => last = "this release has no /readyz, and its Docker health check is still starting".into(),
            Probe::NotReady(why) => last = why,
        }
        if start.elapsed() >= deadline {
            bail!("{name} was not ready by the deadline of {} seconds: {last}", deadline.as_secs());
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Keeps checking a gateway that was admitted, for `soak`: a release that falls over just after it came up is
/// caught before the update calls it done. It fails when the container stops, turns unhealthy, or misses
/// `SOAK_MISSES` probes in a row.
pub async fn soak<R: Runtime>(runtime: &R, name: &str, soak: Duration, gate: &Gate) -> anyhow::Result<()> {
    let start = Instant::now();
    let mut misses = 0;
    while start.elapsed() < soak {
        tokio::time::sleep(POLL.min(soak)).await;
        let detail = runtime.container(name).await?.ok_or_else(|| anyhow!("the container {name} disappeared"))?;
        let after = start.elapsed().as_secs();
        still_up(&detail).map_err(|err| anyhow!("{err:#} during the soak, {after} seconds after it was ready"))?;
        match probe(runtime, &detail, gate).await {
            Probe::Ready | Probe::Absent => misses = 0,
            Probe::NotReady(why) => {
                misses += 1;
                if misses >= SOAK_MISSES {
                    bail!("{name} was not ready during the soak, {after} seconds after it was ready: {why}");
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channels(names: &[&str]) -> Gate {
        Gate::Channels(names.iter().map(|n| n.to_string()).collect())
    }

    #[test]
    fn a_ready_answer_admits_and_a_starting_one_names_what_is_pending() {
        assert_eq!(judge("18789", Some(200), Some(r#"{"ready":true}"#), None, &channels(&[])), Probe::Ready);
        let body = r#"{"ready":false,"coreReady":false,"failing":["startup-sidecars"]}"#;
        assert_eq!(
            judge("18789", Some(503), Some(body), None, &Gate::Core),
            Probe::NotReady("/readyz on port 18789 answered 503: startup-sidecars".into())
        );
    }

    #[test]
    fn a_channel_already_down_before_the_update_does_not_hold_the_new_release_and_a_new_failure_does() {
        let body = r#"{"ready":false,"coreReady":true,"failing":["discord"]}"#;
        assert_eq!(judge("1", Some(503), Some(body), None, &channels(&["discord"])), Probe::Ready);
        assert_eq!(judge("1", Some(503), Some(body), None, &Gate::Core), Probe::Ready);
        assert_eq!(
            judge("1", Some(503), Some(body), None, &channels(&[])),
            Probe::NotReady("/readyz on port 1 answered 503: discord".into())
        );
    }

    #[test]
    fn a_release_without_readyz_and_a_dark_port_are_told_apart() {
        assert_eq!(judge("1", Some(404), None, None, &Gate::Core), Probe::Absent);
        assert_eq!(
            judge("18789", None, None, Some("ECONNREFUSED"), &Gate::Core),
            Probe::NotReady("nothing answered /readyz on port 18789 (ECONNREFUSED)".into())
        );
    }
}
