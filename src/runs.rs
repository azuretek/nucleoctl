//! Detached runs: an update or rollback that outlives the process that started it.
//!
//! An assistant running in the gateway that starts an update is stopped by that update, so `--detach` starts
//! the work again in a process of its own and returns once it is running. Each run has a folder under nucleoctl's
//! state folder holding its log and a state file that reads `starting`, then `running`, and ends `done` or
//! `failed: <reason>`. One run at a time: a running one holds a lock the operating system releases however
//! the process ends, so a run that was killed never blocks the next.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, anyhow, bail};
use serde::Serialize;

/// Overrides where nucleoctl keeps its runs.
pub const STATE_DIR_ENV: &str = "NUCLEOCTL_STATE_DIR";
/// The hidden option a detached run is started with, naming its run.
pub const RUN_ID_ARG: &str = "--run-id";
/// How long a detached run has to say it started.
const START_DEADLINE: Duration = Duration::from_secs(30);

/// nucleoctl's state folder: `NUCLEOCTL_STATE_DIR`, or the platform's usual place for an application's state.
pub fn state_root() -> anyhow::Result<PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(dir) = var(STATE_DIR_ENV) {
        return Ok(dir);
    }
    let base = if cfg!(windows) {
        var("LOCALAPPDATA")
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|home| home.join("Library/Application Support"))
    } else {
        var("XDG_STATE_HOME").or_else(|| var("HOME").map(|home| home.join(".local/state")))
    };
    base.map(|base| base.join("nucleoctl"))
        .ok_or_else(|| anyhow!("cannot tell where to keep nucleoctl's state; set {STATE_DIR_ENV}"))
}

fn runs_dir(root: &Path) -> PathBuf {
    root.join("runs")
}

/// A detached run, as its state file and log describe it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Run {
    pub id: String,
    pub state: String,
    pub log: PathBuf,
    /// The run's "Warning: " lines, such as a model probe that failed while the run itself succeeded.
    pub warnings: Vec<String>,
}

impl Run {
    pub fn done(&self) -> bool {
        self.state == "done"
    }
    pub fn failed(&self) -> bool {
        self.state.starts_with("failed")
    }
}

/// One run, as text.
pub fn render(run: &Run) -> String {
    let mut out =
        format!("{:<10} {}\n{:<10} {}\n{:<10} {}\n", "Run", run.id, "State", run.state, "Log", run.log.display());
    for warning in &run.warnings {
        out.push_str(&format!("{:<10} {warning}\n", "Warning"));
    }
    out
}

/// The last run, as a line under the gateway's status.
pub fn render_last(run: &Run) -> String {
    let warnings = match run.warnings.len() {
        0 => String::new(),
        1 => " (1 warning)".into(),
        n => format!(" ({n} warnings)"),
    };
    format!("{:<10} {}: {}{warnings}\n", "Last run", run.id, run.state)
}

/// One run by id.
pub fn read(root: &Path, id: &str) -> anyhow::Result<Run> {
    if !valid_id(id) {
        bail!("{id:?} is not a run id; run ids look like 20261217T231500Z-1a2b");
    }
    let dir = runs_dir(root).join(id);
    let mut state = fs::read_to_string(dir.join("state"))
        .with_context(|| format!("there is no run {id} in {}", runs_dir(root).display()))?
        .trim()
        .to_string();
    // A running run holds the lock until it ends. With the lock free, it was killed before it could say how it
    // ended, and that is recorded so it never reads as still going.
    if state == "running" && lock(root)?.is_some() {
        state = "failed: it stopped without recording how it ended".to_string();
        write_state(&dir, &state)?;
    }
    let warnings = fs::read_to_string(dir.join("log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.strip_prefix("Warning: "))
        .map(str::to_string)
        .collect();
    Ok(Run { id: id.to_string(), state, log: dir.join("log"), warnings })
}

/// Every run's id, oldest first.
fn ids(root: &Path) -> anyhow::Result<Vec<String>> {
    let entries = match fs::read_dir(runs_dir(root)) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(err) => return Err(err).with_context(|| format!("reading {}", runs_dir(root).display())),
    };
    let mut ids: Vec<String> =
        entries.filter_map(|e| e.ok()?.file_name().into_string().ok()).filter(|n| valid_id(n)).collect();
    ids.sort();
    Ok(ids)
}

/// The run started last, if there has been one.
pub fn latest(root: &Path) -> anyhow::Result<Option<Run>> {
    ids(root)?.last().map(|id| read(root, id)).transpose()
}

fn write_state(dir: &Path, state: &str) -> anyhow::Result<()> {
    // One line, replaced whole, so a reader never sees half of it.
    let tmp = dir.join("state.tmp");
    fs::write(&tmp, format!("{}\n", state.replace(['\n', '\r'], " ")))
        .with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, dir.join("state")).with_context(|| format!("writing {}", dir.join("state").display()))
}

/// A UTC time as `20261217T231530Z`, which sorts as it reads, for ids and for the names of dated copies.
pub fn utc_stamp(now: SystemTime) -> anyhow::Result<String> {
    let (year, month, day, hour, minute, second) = civil(now.duration_since(UNIX_EPOCH)?.as_secs());
    Ok(format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z"))
}

/// A run id: the UTC time it started, then four random hex digits, so ids sort by start time.
fn new_id(now: SystemTime) -> anyhow::Result<String> {
    let mut random = [0u8; 2];
    getrandom::fill(&mut random).map_err(|e| anyhow!("no randomness for a run id: {e}"))?;
    Ok(format!("{}-{:02x}{:02x}", utc_stamp(now)?, random[0], random[1]))
}

fn valid_id(id: &str) -> bool {
    let b = id.as_bytes();
    b.len() == 21
        && b[..8].iter().all(u8::is_ascii_digit)
        && b[8] == b'T'
        && b[9..15].iter().all(u8::is_ascii_digit)
        && &b[15..17] == b"Z-"
        && b[17..].iter().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
}

/// Seconds since 1970 as a UTC date and time, by the proleptic Gregorian calendar.
fn civil(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rest = secs % 86_400;
    // Howard Hinnant's days-to-civil algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day, (rest / 3_600) as u32, (rest % 3_600 / 60) as u32, (rest % 60) as u32)
}

/// Takes the run lock, or `None` while another run holds it.
fn lock(root: &Path) -> anyhow::Result<Option<File>> {
    fs::create_dir_all(root).with_context(|| format!("creating {}", root.display()))?;
    let path = root.join("run.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(err)) => Err(err).with_context(|| format!("locking {}", path.display())),
    }
}

/// The refusal while another run holds the lock, naming the newest run that says it is running.
fn busy(root: &Path) -> anyhow::Error {
    let running = ids(root)
        .unwrap_or_default()
        .into_iter()
        .rev()
        .find(|id| read(root, id).is_ok_and(|run| run.state == "running"));
    match running {
        Some(id) => anyhow!("detached run {id} is still going; nucleoctl status --run {id} shows it"),
        None => anyhow!("another detached run is still going"),
    }
}

/// The arguments a detached run is started with: the caller's, without `--detach`, naming the run.
fn child_args(args: &[OsString], id: &str) -> Vec<OsString> {
    let mut out: Vec<OsString> = args.iter().filter(|a| a.as_os_str() != "--detach").cloned().collect();
    out.push(RUN_ID_ARG.into());
    out.push(id.into());
    out
}

/// On Linux as root with systemd, the run gets a scope of its own, so stopping the service that started it (an
/// assistant's node, say) does not stop the run with it.
fn scope_prefix(id: &str) -> Vec<String> {
    let root = cfg!(target_os = "linux")
        && fs::read_to_string("/proc/self/status")
            .is_ok_and(|s| s.lines().any(|l| l.starts_with("Uid:") && l.split_whitespace().nth(2) == Some("0")));
    let systemd = Path::new("/run/systemd/system").is_dir();
    if root && systemd {
        ["systemd-run", "--scope", "--quiet", "--collect", &format!("--unit=nucleoctl-{id}")].map(String::from).to_vec()
    } else {
        vec![]
    }
}

fn spawn(prefix: &[String], args: &[OsString], dir: &Path, input: Option<&str>) -> anyhow::Result<Child> {
    let exe = std::env::current_exe().context("finding nucleoctl's own path")?;
    let log = OpenOptions::new().create(true).append(true).open(dir.join("log")).context("opening the run's log")?;
    let mut command = match prefix.split_first() {
        Some((program, rest)) => {
            let mut c = Command::new(program);
            c.args(rest).arg("--").arg(&exe);
            c
        }
        None => Command::new(&exe),
    };
    command
        .args(args)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(log.try_clone()?)
        .stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // Its own process group, so a signal to the caller's group does not reach it.
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    let mut child = command.spawn().context("starting the detached run")?;
    if let (Some(text), Some(mut stdin)) = (input, child.stdin.take()) {
        // A run that exits before reading is caught below by its state, so a closed pipe is not an error here.
        let _ = stdin.write_all(text.as_bytes());
    }
    Ok(child)
}

enum Start {
    Running,
    /// It exited without saying it started.
    Exited(String),
}

/// Waits for the run to say it started, or to exit without saying so.
fn wait_started(dir: &Path, child: &mut Child) -> anyhow::Result<Start> {
    let deadline = Instant::now() + START_DEADLINE;
    loop {
        let state = fs::read_to_string(dir.join("state")).unwrap_or_default();
        if state.trim() != "starting" {
            return Ok(Start::Running);
        }
        if let Some(status) = child.try_wait()? {
            return Ok(Start::Exited(status.to_string()));
        }
        if Instant::now() >= deadline {
            bail!("the detached run did not start within {} seconds", START_DEADLINE.as_secs());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Starts this command again as a detached run, passing it `input` on standard input, and returns once it is
/// running. `args` are the caller's arguments without the program name.
pub fn detach(root: &Path, args: &[OsString], input: Option<&str>) -> anyhow::Result<Run> {
    drop(lock(root)?.ok_or_else(|| busy(root))?);
    let id = new_id(SystemTime::now())?;
    let dir = runs_dir(root).join(&id);
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    write_state(&dir, "starting")?;
    let args = child_args(args, &id);
    let prefix = scope_prefix(&id);
    let mut started = wait_started(&dir, &mut spawn(&prefix, &args, &dir, input)?)?;
    if let (Start::Exited(_), false) = (&started, prefix.is_empty()) {
        let mut log = OpenOptions::new().append(true).open(dir.join("log"))?;
        writeln!(log, "nucleoctl: systemd-run could not start the run; starting it directly")?;
        started = wait_started(&dir, &mut spawn(&[], &args, &dir, input)?)?;
    }
    if let Start::Exited(status) = started {
        write_state(&dir, &format!("failed: it exited ({status}) before it started"))?;
        bail!("the detached run exited ({status}) before it started; its log is {}", dir.join("log").display());
    }
    read(root, &id)
}

/// The detached run this process is: it holds the run lock until it ends and records how it ended.
pub struct Running {
    dir: PathBuf,
    _lock: File,
}

/// Becomes run `id`: takes the lock and marks the run running.
pub fn begin(root: &Path, id: &str) -> anyhow::Result<Running> {
    let run = read(root, id)?;
    let dir = run.log.parent().map(Path::to_path_buf).unwrap_or_default();
    // A moment's wait, since reading a run's state takes the lock briefly.
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut held = lock(root)?;
    while held.is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        held = lock(root)?;
    }
    let Some(lock) = held else {
        let err = busy(root);
        write_state(&dir, &format!("failed: {err}"))?;
        return Err(err);
    };
    write_state(&dir, "running")?;
    Ok(Running { dir, _lock: lock })
}

impl Running {
    /// Records how the run ended. Its log already holds the detail.
    pub fn finish(self, outcome: &anyhow::Result<()>) {
        let state = match outcome {
            Ok(()) => "done".to_string(),
            Err(err) => format!("failed: {err:#}"),
        };
        if let Err(err) = write_state(&self.dir, &state) {
            eprintln!("nucleoctl: could not record that the run ended ({state}): {err:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh state folder, removed when dropped.
    struct Root(PathBuf);
    impl Root {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("nucleoctl-runs-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            Root(dir)
        }
        fn run(&self, id: &str, state: &str) {
            let dir = runs_dir(&self.0).join(id);
            fs::create_dir_all(&dir).unwrap();
            write_state(&dir, state).unwrap();
        }
    }
    impl Drop for Root {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn run_ids_name_the_utc_time_they_started_and_sort_by_it() {
        assert_eq!(civil(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(civil(951_782_400), (2000, 2, 29, 0, 0, 0));
        assert_eq!(civil(1_797_549_330), (2026, 12, 17, 23, 15, 30));
        let id = new_id(UNIX_EPOCH + Duration::from_secs(1_797_549_330)).unwrap();
        assert!(id.starts_with("20261217T231530Z-"), "{id}");
        assert!(valid_id(&id), "{id}");
        for bad in ["", "latest", "20261217T231530Z-XYZW", "../20261217T231530Z", "20261217T231530Z-1a2b3"] {
            assert!(!valid_id(bad), "{bad}");
        }
    }

    #[test]
    fn a_run_starts_runs_and_ends_done_or_failed_on_one_line() {
        let root = Root::new("states");
        root.run("20261217T231530Z-0001", "starting");
        assert_eq!(read(&root.0, "20261217T231530Z-0001").unwrap().state, "starting");
        let running = begin(&root.0, "20261217T231530Z-0001").unwrap();
        assert_eq!(read(&root.0, "20261217T231530Z-0001").unwrap().state, "running");
        running.finish(&Ok(()));
        assert!(read(&root.0, "20261217T231530Z-0001").unwrap().done());
        let log = runs_dir(&root.0).join("20261217T231530Z-0001").join("log");
        fs::write(log, "Updated.\nWarning: model probe failed: quota\n").unwrap();
        let run = read(&root.0, "20261217T231530Z-0001").unwrap();
        assert_eq!(run.warnings, ["model probe failed: quota"]);
        assert!(render_last(&run).ends_with("done (1 warning)\n"), "{}", render_last(&run));

        root.run("20261217T231600Z-0002", "starting");
        let running = begin(&root.0, "20261217T231600Z-0002").unwrap();
        running.finish(&Err(anyhow!("the update failed and was rolled back:\nnever healthy")));
        let run = read(&root.0, "20261217T231600Z-0002").unwrap();
        assert!(run.failed());
        assert_eq!(run.state, "failed: the update failed and was rolled back: never healthy");
        assert_eq!(latest(&root.0).unwrap().unwrap().id, "20261217T231600Z-0002");
        assert!(read(&root.0, "../runs").is_err());
    }

    #[test]
    fn a_second_run_is_refused_while_one_holds_the_lock_and_allowed_once_it_ends() {
        let root = Root::new("lock");
        root.run("20261217T231530Z-0001", "starting");
        root.run("20261217T231600Z-0002", "starting");
        let first = begin(&root.0, "20261217T231530Z-0001").unwrap();
        let refused = detach(&root.0, &[], None).unwrap_err().to_string();
        assert!(refused.contains("still going"), "{refused}");
        let err = begin(&root.0, "20261217T231600Z-0002").err().unwrap().to_string();
        assert!(err.contains("detached run 20261217T231530Z-0001 is still going"), "{err}");
        assert!(read(&root.0, "20261217T231600Z-0002").unwrap().failed());
        first.finish(&Ok(()));
        root.run("20261217T231700Z-0003", "starting");
        begin(&root.0, "20261217T231700Z-0003").unwrap().finish(&Ok(()));
    }

    #[test]
    fn a_run_killed_before_it_recorded_its_end_reads_as_failed() {
        let root = Root::new("killed");
        root.run("20261217T231530Z-0001", "running");
        let run = read(&root.0, "20261217T231530Z-0001").unwrap();
        assert_eq!(run.state, "failed: it stopped without recording how it ended");
        assert_eq!(fs::read_to_string(runs_dir(&root.0).join(&run.id).join("state")).unwrap().trim(), run.state);
    }

    #[test]
    fn a_detached_run_drops_detach_and_names_its_run() {
        let args: Vec<OsString> =
            ["update", "--adopt", "--apply", "--detach", "--env-file", "-"].map(OsString::from).to_vec();
        assert_eq!(
            child_args(&args, "20261217T231530Z-0001"),
            ["update", "--adopt", "--apply", "--env-file", "-", "--run-id", "20261217T231530Z-0001"]
                .map(OsString::from)
                .to_vec()
        );
    }
}
