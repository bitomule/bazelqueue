#![forbid(unsafe_code)]
use crate::{
    config::{Config, Paths},
    platform,
    protocol::{self, Event, FastLane, Job, Message, NativeServer, Snapshot},
    recovery::{self, Decision, NativeState, Observation as RecoveryObservation},
    resources::{Monitor, Sample},
    scheduler::{self, Capacity, Pressure},
    stall::{Reading, Stall, Watch},
    store::Store,
    utilization::{Observation, Utilization},
};
use anyhow::{Result, bail};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    net::{UnixListener, UnixStream},
    sync::mpsc,
    time::{interval, sleep},
};

enum Input {
    Message {
        connection: u64,
        message: Message,
        reply: mpsc::Sender<Event>,
    },
    Closed {
        connection: u64,
    },
    Recovered {
        observed: Box<Job>,
        connection: Option<u64>,
        native: NativeState,
        look: Option<Look>,
    },
    Looked {
        id: String,
        look: Look,
    },
}

/// A look at the server of a watched job, and the server itself when the job
/// has none recorded and exactly one serves its workspace.
struct Look {
    reading: Option<Reading>,
    adopted: Option<NativeServer>,
}

/// Timer ticks between sweeps for orphaned build processes: a minute.
const REAP_TICKS: u64 = if cfg!(feature = "test-fixtures") {
    2
} else {
    240
};

/// Test coordinators only ever sweep their own state folder.
fn reap_scope(paths: &Paths) -> PathBuf {
    if cfg!(feature = "test-fixtures") {
        paths
            .root
            .canonicalize()
            .unwrap_or_else(|_| paths.root.clone())
    } else {
        PathBuf::from("/")
    }
}

/// Timer ticks between looks at a running job. Test readings are virtual, so
/// waiting for the real cadence would only slow them down.
const LOOK_TICKS: u64 = if cfg!(feature = "test-fixtures") {
    2
} else {
    20
};

fn sample_resources(
    paths: &Paths,
    config: &Config,
    sampler: &mut platform::ResourceSampler,
    at_ms: u64,
    jobs: &[Job],
) -> Sample {
    #[cfg(feature = "test-fixtures")]
    {
        if let Ok(value) = fs::read_to_string(paths.root.join("resources.json")) {
            let mut sample: Sample = serde_json::from_str(&value).unwrap_or_default();
            sample.at_ms = serde_json::from_str::<serde_json::Value>(&value)
                .ok()
                .and_then(|value| value.get("at_ms").and_then(serde_json::Value::as_u64))
                .unwrap_or(at_ms);
            return sample;
        }
        if let Ok(value) = fs::read_to_string(paths.root.join("pressure")) {
            let memory = config.memory_capacity_mib
                + config
                    .memory_safety_mib
                    .max(config.memory_capacity_mib / 10);
            return Sample {
                at_ms,
                pressure: value.trim().parse().ok(),
                total_mib: memory,
                available_mib: Some(memory),
                swap_in_bytes: Some(0),
                swap_out_bytes: Some(0),
                swap_used_mib: Some(0),
                disk_free_mib: Some(config.disk_safety_mib),
                ..Sample::default()
            };
        }
    }
    let mut sample = sampler.sample(at_ms);
    sample.disk_free_mib = free_disk_mib(&paths.root, jobs, config.disk_safety_mib);
    sample
}

/// Free space the safety margin is judged against, from the queue state and from the output
/// base of every job still in play.
fn free_disk_mib(root: &Path, jobs: &[Job], margin_mib: u64) -> Option<u64> {
    let output_bases: std::collections::BTreeSet<_> = jobs
        .iter()
        .filter(|job| !job.terminal() && job.request.prepared)
        .map(|job| Path::new(&job.request.lane))
        .collect();
    disk_headroom(
        platform::free_disk_mib([root]),
        platform::free_disk_mib(output_bases),
        margin_mib,
    )
}

/// The margin is judged where the builds write, which is their output base once Bazel has named
/// it. The queue state only needs a small floor, since it holds the database and the logs and
/// not the build output.
fn disk_headroom(state: Option<u64>, output_bases: Option<u64>, margin_mib: u64) -> Option<u64> {
    match state? {
        free if free < STATE_FLOOR_MIB => Some(free),
        free => Some(output_bases.unwrap_or_else(|| free.max(margin_mib))),
    }
}

fn read_server(paths: &Paths, job: &Job, server: &NativeServer, at_ms: u64) -> Reading {
    #[cfg(feature = "test-fixtures")]
    if let Ok(value) = fs::read_to_string(paths.root.join("stall.json"))
        && let Ok(reading) = serde_json::from_str(&value)
    {
        return reading;
    }
    let _ = paths;
    Reading {
        at_ms,
        events: job
            .progress
            .as_ref()
            .and_then(|progress| progress.events.as_deref())
            .and_then(platform::fingerprint),
        log: platform::fingerprint(&Path::new(&server.output_base).join("command.log")),
        children: platform::descendants(&server.identity).map(|members| members.len() as u32),
        cpu_ms: platform::tree_cpu_seconds(&server.identity).map(|cpu| (cpu * 1000.0) as u64),
        clients: platform::established_clients(&server.identity),
    }
}

fn look(paths: &Paths, job: &Job, at_ms: u64) -> Look {
    let adopted = job
        .server
        .is_none()
        .then(|| platform::bazel_servers(&job.request.workspace).ok())
        .flatten()
        .filter(|servers| servers.len() == 1)
        .and_then(|mut servers| servers.pop());
    Look {
        reading: job
            .server
            .as_ref()
            .or(adopted.as_ref())
            .map(|server| read_server(paths, job, server, at_ms)),
        adopted,
    }
}

fn record_look(
    paths: &Paths,
    store: &Store,
    id: &str,
    look: Look,
    watches: &mut HashMap<String, Watch>,
    window_ms: u64,
) -> Result<()> {
    let Some(mut job) = store
        .jobs()?
        .into_iter()
        .find(|job| job.request.id == id && job.watched())
    else {
        return Ok(());
    };
    if job.server.is_none() && look.adopted.is_some() {
        job.server = look.adopted;
        store.save(&job)?;
    }
    let Some(reading) = look.reading else {
        return Ok(());
    };
    let verdict = watches
        .entry(id.to_owned())
        .or_default()
        .observe(reading, window_ms);
    #[cfg(feature = "test-fixtures")]
    platform::atomic_write(
        &paths.root.join("stall-read"),
        reading.at_ms.to_string().as_bytes(),
    )?;
    let _ = paths;
    if let Some(stall) = verdict
        && job.stall.is_none()
        && job.code.is_none()
    {
        recovery::record_stall(&mut job, stall);
        store.save(&job)?;
    }
    Ok(())
}

async fn connection(stream: UnixStream, number: u64, send: mpsc::Sender<Input>) -> Result<()> {
    let standard = stream.into_std()?;
    if platform::peer_uid(&standard)? != platform::uid() {
        bail!("foreign socket peer");
    }
    let stream = UnixStream::from_std(standard)?;
    let (reader, mut writer) = stream.into_split();
    let mut reader = protocol::Framed::new(reader);
    let hello: Message = protocol::receive(&mut reader).await?;
    if !matches!(
        hello,
        Message::Hello {
            protocol: protocol::PROTOCOL
        }
    ) {
        bail!("incompatible control protocol");
    }
    protocol::send(
        &mut writer,
        &Event::Hello {
            protocol: protocol::PROTOCOL,
        },
    )
    .await?;
    let (reply, mut events) = mpsc::channel(32);
    loop {
        tokio::select! {
            value=protocol::receive::<_,Message>(&mut reader)=> {
                send.send(Input::Message {connection:number,message:value?,reply:reply.clone()}).await?;
            }
            value=events.recv()=> {
                match value {Some(event)=>protocol::send(&mut writer,&event).await?,None=>break}
            }
        }
    }
    Ok(())
}

pub async fn connect(paths: &Paths) -> Result<protocol::Framed<UnixStream>> {
    Ok(connect_peer(paths).await?.0)
}

async fn connect_peer(paths: &Paths) -> Result<(protocol::Framed<UnixStream>, u32)> {
    let stream = UnixStream::connect(&paths.socket).await?;
    let standard = stream.into_std()?;
    if platform::peer_uid(&standard)? != platform::uid() {
        bail!("coordinator belongs to another user");
    }
    let peer = platform::peer_pid(&standard)?;
    let mut stream = protocol::Framed::new(UnixStream::from_std(standard)?);
    protocol::send(
        &mut stream,
        &Message::Hello {
            protocol: protocol::PROTOCOL,
        },
    )
    .await?;
    if !matches!(
        protocol::receive::<_, Event>(&mut stream).await?,
        Event::Hello {
            protocol: protocol::PROTOCOL
        }
    ) {
        bail!("incompatible coordinator protocol");
    }
    Ok((stream, peer))
}

pub async fn ensure(paths: &Paths) -> Result<protocol::Framed<UnixStream>> {
    Ok(ensure_from(paths, &launcher(paths)?).await?.0)
}

/// Guardians outlive upgrades, so they start the installed coordinator rather
/// than their own retained image.
fn launcher(paths: &Paths) -> Result<PathBuf> {
    #[cfg(feature = "test-fixtures")]
    if std::env::var_os("BAZELQUEUE_FIXTURE_COORDINATOR").is_some() {
        return Ok(std::env::current_exe()?.canonicalize()?);
    }
    match paths.root.join("current").canonicalize() {
        Ok(installed) => Ok(installed),
        Err(_) => Ok(std::env::current_exe()?.canonicalize()?),
    }
}

async fn ensure_from(paths: &Paths, program: &Path) -> Result<(protocol::Framed<UnixStream>, u32)> {
    if let Ok(connection) = connect_peer(paths).await {
        return Ok(connection);
    }
    let log = daemon_log(paths)?;
    use std::os::unix::process::CommandExt;
    let mut command = std::process::Command::new(program);
    command.process_group(0);
    command
        .args(["daemon", "run"])
        .env("BAZELQUEUE_HOME", &paths.root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log);
    let mut child = command.spawn()?;
    for _ in 0..100 {
        if let Ok(connection) = connect_peer(paths).await {
            return Ok(connection);
        }
        if let Some(status) = child.try_wait()?
            && !status.success()
        {
            bail!(
                "coordinator failed to start ({status}); inspect {}",
                paths.root.join("daemon.log").display()
            );
        }
        sleep(Duration::from_millis(20)).await;
    }
    bail!("coordinator did not become ready; no command has been started")
}

pub async fn control(paths: &Paths, operation: &str, id: Option<String>) -> Result<Event> {
    let mut stream = ensure(paths).await?;
    protocol::send(
        &mut stream,
        &Message::Control {
            operation: operation.into(),
            id,
        },
    )
    .await?;
    let event = protocol::receive(&mut stream).await?;
    if let Event::Error { message } = event {
        bail!("{message}");
    }
    Ok(event)
}

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn runs(snapshot: &Snapshot, executable: &Path) -> bool {
    snapshot.version == VERSION
        && snapshot
            .executable
            .as_deref()
            .is_some_and(|running| platform::same_image(running, executable))
}

pub fn describe_version(snapshot: &Snapshot) -> &str {
    if snapshot.version.is_empty() {
        "unreported (older)"
    } else {
        &snapshot.version
    }
}

pub fn skew(snapshot: &Snapshot) -> Option<String> {
    (snapshot.version != VERSION).then(|| {
        format!(
            "coordinator {} runs bazelqueue {}, but this bazelqueue is {VERSION}; run `bazelqueue setup` to finish the upgrade",
            snapshot.daemon.pid,
            describe_version(snapshot)
        )
    })
}

pub struct Replaced {
    pub previous: Snapshot,
    pub current: Snapshot,
}

/// What released coordinators answer to `retire` while requests execute.
pub const BUSY_REFUSAL: &str =
    "requests are executing; the coordinator can be replaced once they finish";
const SUCCESSOR: &str = "BAZELQUEUE_SUCCESSOR";
const STATE_FLOOR_MIB: u64 = 1024;

/// Replaces a running coordinator that is not `executable` at this version.
/// A successor started from `executable` already waits on the coordinator lock
/// when the old one exits, so guardians that relaunch their own older image
/// find the lock taken and reconnect to the successor, which recovers queued
/// and executing requests from the durable store.
pub async fn hand_over(paths: &Paths, executable: &Path) -> Result<Option<Replaced>> {
    let mut previous = None;
    for _ in 0..3 {
        let (mut stream, peer) = ensure_from(paths, executable).await?;
        let snapshot = request_status(&mut stream).await?;
        if runs(&snapshot, executable) {
            return Ok(previous.map(|previous| Replaced {
                previous,
                current: snapshot,
            }));
        }
        let mut successor = successor(paths, executable).await?;
        let outcome = match retire(&mut stream, peer, &snapshot).await {
            Ok(interrupt) => {
                drop(stream);
                retired(paths, &snapshot, interrupt, &mut successor).await
            }
            Err(error) => Err(error),
        };
        if let Err(error) = outcome {
            let _ = successor.start_kill();
            return Err(error);
        }
        previous.get_or_insert(snapshot);
    }
    bail!("an older coordinator kept replacing the installed one")
}

async fn successor(paths: &Paths, program: &Path) -> Result<tokio::process::Child> {
    use std::os::unix::process::CommandExt;
    use tokio::io::AsyncBufReadExt;
    let log = daemon_log(paths)?;
    let mut command = tokio::process::Command::new(program);
    command.as_std_mut().process_group(0);
    command
        .args(["daemon", "run"])
        .env("BAZELQUEUE_HOME", &paths.root)
        .env(SUCCESSOR, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(log);
    let mut child = command.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("successor stdout missing"))?;
    let mut line = String::new();
    let announced = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::io::BufReader::new(stdout).read_line(&mut line),
    )
    .await;
    if !matches!(announced, Ok(Ok(_))) || line.trim() != "waiting" {
        let _ = child.start_kill();
        bail!(
            "the installed coordinator did not start; inspect {}",
            paths.root.join("daemon.log").display()
        );
    }
    Ok(child)
}

/// Returns whether the coordinator has to be interrupted instead.
async fn retire(
    stream: &mut protocol::Framed<UnixStream>,
    peer: u32,
    snapshot: &Snapshot,
) -> Result<bool> {
    protocol::send(
        stream,
        &Message::Control {
            operation: "retire".into(),
            id: None,
        },
    )
    .await?;
    let interrupt = match protocol::receive::<_, Event>(stream).await {
        Ok(Event::Error { message })
            if message == "unknown control operation" || message == BUSY_REFUSAL =>
        {
            true
        }
        Ok(Event::Error { message }) => bail!("{message}"),
        Ok(_) | Err(_) => false,
    };
    if interrupt && (peer != snapshot.daemon.pid || !platform::alive(&snapshot.daemon)) {
        bail!(
            "cannot verify that process {} is the coordinator; refusing to signal it",
            snapshot.daemon.pid
        );
    }
    Ok(interrupt)
}

async fn request_status(stream: &mut protocol::Framed<UnixStream>) -> Result<Snapshot> {
    protocol::send(
        stream,
        &Message::Control {
            operation: "status".into(),
            id: None,
        },
    )
    .await?;
    match protocol::receive(stream).await? {
        Event::Snapshot { snapshot } => Ok(snapshot),
        Event::Error { message } => bail!("{message}"),
        _ => bail!("coordinator returned no snapshot"),
    }
}

async fn retired(
    paths: &Paths,
    snapshot: &Snapshot,
    interrupt: bool,
    successor: &mut tokio::process::Child,
) -> Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut signal_at = tokio::time::Instant::now();
    loop {
        if let Ok(Ok((_, peer))) =
            tokio::time::timeout(Duration::from_millis(500), connect_peer(paths)).await
            && peer != snapshot.daemon.pid
        {
            return Ok(());
        }
        if successor.try_wait()?.is_some() {
            return Ok(());
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            bail!(
                "coordinator {} (bazelqueue {}) did not exit",
                snapshot.daemon.pid,
                describe_version(snapshot)
            );
        }
        if interrupt && now >= signal_at {
            platform::signal_pid(snapshot.daemon.pid, libc::SIGINT);
            signal_at = now + Duration::from_millis(250);
        }
        sleep(Duration::from_millis(20)).await;
    }
}

struct Daemon {
    identity: platform::Identity,
    version: String,
    executable: Option<PathBuf>,
    #[cfg(feature = "test-fixtures")]
    legacy: bool,
    #[cfg(feature = "test-fixtures")]
    released: bool,
}

impl Daemon {
    fn current() -> Result<Self> {
        #[allow(unused_mut)]
        let mut daemon = Self {
            identity: platform::current_identity()?,
            version: VERSION.into(),
            executable: std::env::current_exe()
                .and_then(|path| path.canonicalize())
                .ok(),
            #[cfg(feature = "test-fixtures")]
            legacy: false,
            #[cfg(feature = "test-fixtures")]
            released: false,
        };
        #[cfg(feature = "test-fixtures")]
        match std::env::var("BAZELQUEUE_FIXTURE_COORDINATOR").as_deref() {
            Ok("legacy") => {
                daemon.version.clear();
                daemon.executable = None;
                daemon.legacy = true;
            }
            Ok(version) => {
                daemon.version = version.into();
                daemon.released = true;
            }
            Err(_) => {}
        }
        Ok(daemon)
    }
    fn retires(&self) -> bool {
        #[cfg(feature = "test-fixtures")]
        if self.legacy {
            return false;
        }
        true
    }
    fn refuses_busy_retire(&self) -> bool {
        #[cfg(feature = "test-fixtures")]
        if self.released {
            return true;
        }
        false
    }
    fn reload(&self, paths: &Paths) -> Result<Config> {
        #[cfg(feature = "test-fixtures")]
        if self.legacy
            && fs::read_to_string(&paths.config)
                .is_ok_and(|text| text.contains("constrained_divisor"))
        {
            bail!(
                "invalid bazelqueue configuration: TOML parse error: unknown field `constrained_divisor`"
            );
        }
        Config::load(paths)
    }
}

/// A runner writes its receipt before it reports `Finish`, so the receipt
/// outlives that message whenever the message arrives first. Receipts are
/// listed before the jobs are read: a receipt only exists for a registered job.
fn settle_receipts(paths: &Paths, store: &Store) -> Result<()> {
    let Ok(entries) = fs::read_dir(&paths.root) else {
        return Ok(());
    };
    let receipts: Vec<(String, PathBuf)> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let id = entry
                .file_name()
                .to_str()?
                .strip_prefix("receipt-")?
                .to_owned();
            Some((id, entry.path()))
        })
        .collect();
    if receipts.is_empty() {
        return Ok(());
    }
    let mut jobs = store.jobs()?;
    for (id, receipt) in receipts {
        let outcome = fs::read(&receipt)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<(i32, bool)>(&bytes).ok());
        match jobs.iter_mut().find(|job| job.request.id == id) {
            Some(job) if !job.terminal() => {
                let Some((code, stopped)) = outcome else {
                    continue;
                };
                let reason = crate::summary::load(paths, &id)
                    .ok()
                    .flatten()
                    .and_then(|summary| summary.reason)
                    .or_else(|| {
                        let prior = job.reason.as_deref()?.split("; recovery pending:").next()?;
                        (!prior.is_empty() && !prior.starts_with("recovery pending:"))
                            .then(|| prior.to_owned())
                    });
                recovery::record_finish(job, code, stopped, reason);
                store.save(job)?;
            }
            Some(job) => {
                if job.code.is_none()
                    && let Some((code, _)) = outcome
                {
                    job.code = Some(code);
                    store.save(job)?;
                }
            }
            None => {}
        }
        let _ = fs::remove_file(receipt);
    }
    Ok(())
}

async fn observe_native(job: &Job) -> NativeState {
    if job.request.command == "exec" {
        return NativeState::Gone;
    }
    // The known server does not depend on a global process scan: an unrelated
    // Java process with inaccessible arguments must not strand this request.
    if let Some(server) = job.server.as_ref() {
        return crate::native_server::probe_known(server).await;
    }
    let Ok(servers) = platform::bazel_servers(&job.request.workspace) else {
        return NativeState::Unknown;
    };
    if servers.is_empty() {
        return NativeState::Gone;
    }
    for server in &servers {
        match crate::native_server::probe(server).await {
            NativeState::Idle => {}
            NativeState::Unresponsive => return NativeState::Unknown,
            state => return state,
        }
    }
    NativeState::Idle
}

#[allow(clippy::too_many_arguments)]
async fn apply_recovery(
    paths: &Paths,
    store: &Store,
    observed: &Job,
    connection: Option<u64>,
    current_connection: Option<u64>,
    native: NativeState,
    unresponsive_for: Duration,
    stall: Option<Stall>,
) -> Result<()> {
    let jobs = store.jobs()?;
    let Some(mut job) = jobs
        .iter()
        .find(|job| job.request.id == observed.request.id)
        .cloned()
    else {
        return Ok(());
    };
    if !recovery::current(observed, &job, connection, current_connection) {
        return Ok(());
    }
    let observation = RecoveryObservation {
        owner_alive: platform::alive(&job.request.owner),
        child_alive: job.child.as_ref().is_some_and(platform::alive)
            || job.retiring_server.as_ref().is_some_and(platform::alive),
        native,
        unresponsive_for,
        other_owner: other_owner(&job, &jobs),
        stall,
    };
    match recovery::decide(&job, observation) {
        Decision::Finish(reason) => {
            if job.code.is_none()
                && let Ok(Some(summary)) = crate::summary::load(paths, &job.request.id)
            {
                job.code = Some(summary.exit_code);
                job.reason = summary.reason;
            }
            recovery::finish(&mut job, reason);
        }
        Decision::Wait(reason) => recovery::pending(&mut job, reason),
        Decision::StopClient => {
            let Some(child) = job.child.as_ref().filter(|child| platform::alive(child)) else {
                return Ok(());
            };
            let _ = platform::signal_group(child.pid, libc::SIGKILL);
            recovery::pending(&mut job, "stopped the client of a stalled job");
        }
        Decision::StopStalled => {
            let server = job
                .server
                .as_ref()
                .expect("recovery requires a recorded server");
            if !platform::server_matches(server) {
                return Ok(());
            }
            job.retiring_server = Some(server.identity.clone());
            recovery::pending(&mut job, "retiring stalled server and its process tree");
        }
        Decision::StopServer => {
            let server = job
                .server
                .as_ref()
                .expect("recovery requires a recorded server");
            if crate::native_server::can_retire(server)
                .await
                .unwrap_or(false)
            {
                job.retiring_server = Some(server.identity.clone());
                job.reason = Some(
                    "recovery pending: retiring unresponsive orphan server; verifying leaf".into(),
                );
            } else {
                return Ok(());
            }
        }
    }
    store.save(&job)
}

fn other_owner(job: &Job, jobs: &[Job]) -> bool {
    jobs.iter().any(|other| {
        if other.request.id == job.request.id
            || !(other.holds_capacity() || other.state == "run_phase")
            || !other.request.shares_lane(&job.request)
        {
            return false;
        }
        let same_server = other
            .server
            .as_ref()
            .zip(job.server.as_ref())
            .is_some_and(|(a, b)| a.identity == b.identity && a.output_base == b.output_base);
        !(other.state == "quarantined"
            && same_server
            && !platform::alive(&other.request.owner)
            && !other.child.as_ref().is_some_and(platform::alive)
            && !other.retiring_server.as_ref().is_some_and(platform::alive))
    })
}

/// A persisted intent always repeats ownership and leaf verification, including
/// after restart. It is never an unconditional permission to kill a PID list.
fn advance_retirement(store: &Store, job: &mut Job, stalled: bool) -> Result<()> {
    let Some(owner) = job.retiring_server.clone() else {
        return Ok(());
    };
    if !platform::alive(&owner) {
        return Ok(());
    }
    let protected = platform::alive(&job.request.owner)
        || job.child.as_ref().is_some_and(platform::alive)
        || other_owner(job, &store.jobs()?);
    // A stalled server's output base may be gone: its recorded identity and
    // argv are what remain, and the evidence stands in for the metadata.
    let matches = |server: &NativeServer| {
        server.identity == owner
            && if stalled {
                platform::server_matches(server)
            } else {
                crate::native_server::retirement_matches(server)
            }
    };
    let matched = job.server.as_ref().is_some_and(matches);
    if !protected && matched {
        platform::signal_verified(&owner, libc::SIGSTOP)?;
        match platform::stopped_leaf(&owner) {
            Ok(None) => return Ok(()),
            Ok(Some(_))
                if stalled
                    && !other_owner(job, &store.jobs()?)
                    && job.server.as_ref().is_some_and(matches) =>
            {
                platform::kill_tree(&owner)?;
                recovery::pending(job, "stopped stalled server tree; verifying exit");
                return store.save(job);
            }
            Ok(Some(true))
                if !other_owner(job, &store.jobs()?)
                    && job
                        .server
                        .as_ref()
                        .is_some_and(crate::native_server::retirement_matches) =>
            {
                // The actor has granted no new work while checking the leaf.
                // Re-read all current owners before the final signal.
                platform::signal_verified(&owner, libc::SIGKILL)?;
                job.reason = Some(
                    "recovery pending: stopped unresponsive orphan server; verifying exit".into(),
                );
                return store.save(job);
            }
            _ => {}
        }
    }
    // Children or uncertain native evidence: resume the exact old process,
    // preserve its reservation, and never signal any descendant.
    platform::signal_verified(&owner, libc::SIGCONT)?;
    job.retiring_server = None;
    job.reason = Some(
        "recovery pending: server has children or ownership is uncertain; retirement refused"
            .into(),
    );
    store.save(job)
}

/// A previous coordinator's liveness observation is not authority for this one.
/// Resume its exact stopped process, discard the intent, and require fresh
/// probes/grace before any new retirement. No saved intent is replayed as kill.
fn restore_retirements(store: &Store) -> Result<()> {
    for mut job in store.jobs()? {
        if let Some(owner) = job.retiring_server.take() {
            if job.terminal() {
                store.save(&job)?;
                continue;
            }
            if job
                .server
                .as_ref()
                .is_some_and(|server| server.identity == owner)
            {
                platform::signal_verified(&owner, libc::SIGCONT)?;
            }
            job.reason =
                Some("recovery pending: interrupted retirement; rechecking native liveness".into());
            store.save(&job)?;
        }
    }
    Ok(())
}

fn notify(reply: &mpsc::Sender<Event>, event: Event) {
    let _ = reply.try_send(event);
}

fn announce() -> Result<()> {
    use std::io::Write;
    let mut stdout = std::io::stdout();
    writeln!(stdout, "waiting")?;
    stdout.flush()?;
    Ok(())
}

/// Waits for the coordinator being retired to release the lock. The successor
/// is already blocked in the kernel when that happens, so it takes the lock
/// before any process started afterwards can.
async fn succeed(paths: &Paths) -> Result<fs::File> {
    let path = paths.root.join("daemon.lock");
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = sender.send(platform::wait_lock(&path));
    });
    announce()?;
    match tokio::time::timeout(Duration::from_secs(30), receiver).await {
        Ok(Ok(lock)) => lock,
        _ => bail!("the coordinator being replaced did not exit"),
    }
}

fn daemon_log(paths: &Paths) -> Result<std::fs::File> {
    let location = paths.root.join("daemon.log");
    if let Ok(config) = Config::load(paths) {
        let _ = platform::rotate_log(&location, config.log_limit_bytes);
    }
    platform::private_file(&location)
}

pub async fn run(paths: Paths) -> Result<()> {
    let successor = std::env::var_os(SUCCESSOR).is_some();
    let _lock = match platform::lock(&paths.root.join("daemon.lock")) {
        Ok(lock) if successor => {
            announce()?;
            lock
        }
        Ok(lock) => lock,
        Err(_) if successor => succeed(&paths).await?,
        Err(_) => return Ok(()),
    };
    let store = Store::open(&paths)?;
    restore_retirements(&store)?;
    platform::sweep_leases(&paths.root.join("leases"));
    let mut config = Config::load(&paths)?;
    if fs::symlink_metadata(&paths.socket).is_ok() {
        fs::remove_file(&paths.socket)?;
    }
    let listener = UnixListener::bind(&paths.socket)?;
    let (tx, mut rx) = mpsc::channel(128);
    let mut timer = interval(Duration::from_millis(250));
    let mut sessions: HashMap<String, (u64, mpsc::Sender<Event>)> = HashMap::new();
    let mut connection_ids: HashMap<u64, String> = HashMap::new();
    let mut notices: BTreeMap<String, (usize, String)> = BTreeMap::new();
    let mut count = 0_u64;
    let daemon = Daemon::current()?;
    let started = Instant::now();
    let mut sampler = platform::ResourceSampler::default();
    let mut monitor = Monitor::default();
    monitor.update(
        sample_resources(&paths, &config, &mut sampler, 0, &store.jobs()?),
        &config,
    );
    let mut usage = store.utilization()?;
    let mut lane_memory = store.lane_memory()?;
    let mut last_flush = Instant::now();
    let mut resident = HashMap::<String, u64>::new();
    let mut reserved_mib = HashMap::<String, u64>::new();
    let mut tick = 0;
    let reaped = Arc::new(AtomicU64::new(0));
    let sweeping = Arc::new(AtomicBool::new(false));
    let mut probing = std::collections::HashSet::new();
    let mut unresponsive: HashMap<String, tokio::time::Instant> = HashMap::new();
    let mut watches: HashMap<String, Watch> = HashMap::new();
    let mut looking = std::collections::HashSet::new();
    let mut deferred: HashMap<String, tokio::time::Instant> = HashMap::new();
    loop {
        let mut reschedule = false;
        tokio::select! {
            incoming=listener.accept()=> {
                let (stream,_)=incoming?;count+=1;let number=count;let sender=tx.clone();
                tokio::spawn(async move {let _=connection(stream,number,sender.clone()).await;let _=sender.send(Input::Closed {connection:number}).await;});
            }
            input=rx.recv()=> {
                reschedule = !matches!(&input,Some(Input::Message {message:Message::Control {operation,..},..}) if operation=="status");
                match input {
                    Some(Input::Closed {connection})=> {
                        reschedule=connection_ids.contains_key(&connection);
                        if let Some(id)=connection_ids.remove(&connection)
                            && sessions.get(&id).is_some_and(|(current,_)|*current==connection) {sessions.remove(&id);notices.remove(&id);}
                    }
                    Some(Input::Looked {id,look})=>{
                        looking.remove(&id);
                        record_look(&paths,&store,&id,look,&mut watches,config.stall_window_ms())?;
                    }
                    Some(Input::Recovered {observed,connection,native,look})=>{
                        let id=&observed.request.id;
                        probing.remove(id);
                        if let Some(look)=look {record_look(&paths,&store,id,look,&mut watches,config.stall_window_ms())?;}
                        let elapsed=if native==NativeState::Unresponsive {
                            unresponsive.entry(id.clone()).or_insert_with(tokio::time::Instant::now).elapsed()
                        }else {unresponsive.remove(id);Duration::ZERO};
                        let stall=watches.get(id).and_then(Watch::stalled);
                        apply_recovery(&paths,&store,&observed,connection,sessions.get(id).map(|(connection,_)|*connection),native,elapsed,stall).await?;
                    }
                    Some(Input::Message {connection,message:Message::Defer,reply})=> {
                        if let Some(id)=connection_ids.get(&connection).filter(|id|sessions.get(*id).is_some_and(|(current,_)|*current==connection))&& let Some(mut job)=store.jobs()?.into_iter().find(|job|&job.request.id==id && job.state=="preparing") {job.state="queued".into();if let FastLane::Checking {queued}=&job.fast {job.request.budget=queued.clone();job.fast=FastLane::Declined;}store.save(&job)?;deferred.insert(id.clone(),tokio::time::Instant::now()+Duration::from_secs(1));notify(&reply,Event::Queued {position:scheduler::queue_position(&store.jobs()?,&job),reason:"native server is busy".into()});}
                    }
                    Some(Input::Message {connection,message,reply})=> {
                        if matches!(&message, Message::Control {operation,..} if operation=="retire") && daemon.retires() {
                            if daemon.refuses_busy_retire() && store.jobs()?.iter().any(|job|!job.terminal() && job.state!="queued") {
                                notify(&reply,Event::Error {message:BUSY_REFUSAL.into()});
                                continue;
                            }
                            notify(&reply,Event::Ack);
                            break;
                        }
                        if matches!(&message, Message::Control {operation,..} if operation=="resume") {
                            match daemon.reload(&paths) {
                                Ok(updated)=>config=updated,
                                Err(error)=>{notify(&reply,Event::Error {message:error.to_string()});continue;},
                            }
                        }
                        let result=handle(&paths,&store,&config,&daemon,&monitor,&usage,reaped.load(Ordering::SeqCst),connection,message,&reply,&mut sessions,&mut connection_ids);
                        if let Err(error)=result {notify(&reply,Event::Error {message:error.to_string()});}
                    }
                    None=>break,
                }
            }
            _=timer.tick()=> {
                let _ = platform::rotate_stderr_log(&paths.root.join("daemon.log"), config.log_limit_bytes);
                reschedule=true;
                tick+=1;
                if tick % REAP_TICKS == 0 && !sweeping.swap(true, Ordering::SeqCst) {
                    let (scope,reaped,sweeping)=(reap_scope(&paths),reaped.clone(),sweeping.clone());
                    tokio::task::spawn_blocking(move || {
                        reaped.fetch_add(crate::orphans::reap(&scope), Ordering::SeqCst);
                        sweeping.store(false, Ordering::SeqCst);
                    });
                }
                if tick%4==0 {
                    if let Ok(updated)=Config::load(&paths) {config=updated;}
                    let sampled_jobs=store.jobs()?;
                    let sample=sample_resources(&paths, &config, &mut sampler, started.elapsed().as_millis() as u64, &sampled_jobs);
                    crate::resources::refresh_resident(&sample,&mut resident,||sampled_jobs.iter().filter_map(|job|Some((job.request.id.clone(),platform::process_memory(&crate::resources::resident_owners(&sampled_jobs,job)?)))).collect());
                    let builds=sampled_jobs.iter().filter(|job|job.holds_build_capacity() && job.request.prepared).filter_map(|job|Some((job.request.id.clone(),job.request.lane.clone(),*resident.get(&job.request.id)?)));
                    reserved_mib.retain(|id,_|sampled_jobs.iter().any(|job|&job.request.id==id));
                    reserved_mib.extend(sampled_jobs.iter().filter(|job|job.holds_build_capacity()).map(|job|(job.request.id.clone(),job.request.budget.memory_mib)));
                    let ended=lane_memory.observe(builds);
                    if !ended.is_empty() {
                        store.save_lane_memory(&lane_memory)?;
                        for (id,peak) in ended {
                            if let Some(reserved)=reserved_mib.get(&id) {usage.record_run(unix_ms(),*reserved,peak);}
                        }
                    }
                    monitor.update(sample, &config);
                }

            }
            _=tokio::signal::ctrl_c()=>break,
        }
        if reschedule {
            let mode = monitor.mode();
            settle_receipts(&paths, &store)?;
            let mut jobs = store.jobs()?;
            let window_ms = config.stall_window_ms();
            watches.retain(|id, _| {
                window_ms > 0
                    && jobs
                        .iter()
                        .any(|job| &job.request.id == id && !job.terminal())
            });
            let previous_budgets: HashMap<_, _> = jobs
                .iter()
                .map(|job| (job.sequence, job.request.budget.clone()))
                .collect();
            for job in &mut jobs {
                if job.terminal() {
                    continue;
                }
                if job.state == "queued"
                    && job.metered()
                    && (job.request.budget.cpu > config.cpu_capacity
                        || job.request.budget.memory_mib > config.memory_capacity_mib)
                {
                    job.request.budget = config.budget(!job.request.budget.exclusive);
                }
                if job.state == "queued" && job.metered() {
                    scheduler::fit_queued(&mut job.request.budget, &config, mode);
                }
                if !platform::alive(&job.request.owner) {
                    let retiring = job.retiring_server.is_some();
                    let stalled = watches
                        .get(&job.request.id)
                        .and_then(Watch::stalled)
                        .is_some_and(|stall| stall.orphaned());
                    advance_retirement(&store, job, stalled)?;
                    if retiring && job.retiring_server.is_none() {
                        unresponsive.remove(&job.request.id);
                    }
                    if job.state == "queued" {
                        job.judge_wait(None, unix_ms());
                        job.state = "cancelled".into();
                        job.code = Some(130);
                        job.reason = Some("guardian disappeared while queued".into());
                        if let Some((_, reply)) = sessions.get(&job.request.id) {
                            notify(
                                reply,
                                Event::Error {
                                    message: "guardian disappeared while queued".into(),
                                },
                            );
                        }
                    } else if job.state == "run_phase" {
                        if let Some(child) =
                            job.child.as_ref().filter(|child| platform::alive(child))
                        {
                            let _ = platform::signal_group(child.pid, libc::SIGINT);
                        } else {
                            job.state = "cancelled".into();
                        }
                    } else if job
                        .server
                        .as_ref()
                        .is_some_and(|server| platform::alive(&server.identity))
                        || job.child.as_ref().is_some_and(platform::alive)
                        || job.retiring_server.as_ref().is_some_and(platform::alive)
                    {
                        job.state = "quarantined".into();
                    } else if ((job.state == "starting" || job.state == "preparing")
                        && job.child.is_none())
                        || job.request.command == "exec"
                    {
                        recovery::finish(job, "guardian disappeared; owned execution ended");
                    } else {
                        job.state = "quarantined".into();
                    }
                    store.save(job)?;
                }
                let stalled = watches
                    .get(&job.request.id)
                    .and_then(Watch::stalled)
                    .is_some();
                if tick % 4 == 0
                    && job.state == "quarantined"
                    && (stalled
                        || job
                            .child
                            .as_ref()
                            .is_none_or(|child| !platform::alive(child)))
                    && !probing.contains(&job.request.id)
                {
                    let id = job.request.id.clone();
                    let observed = Box::new(job.clone());
                    let connection = sessions.get(&id).map(|(connection, _)| *connection);
                    probing.insert(id.clone());
                    let sender = tx.clone();
                    let paths = paths.clone();
                    tokio::spawn(async move {
                        // Before the probe: its own connection must not count as a client.
                        let look = (window_ms > 0 && observed.watched())
                            .then(|| look(&paths, &observed, started.elapsed().as_millis() as u64));
                        let native = tokio::time::timeout(
                            Duration::from_secs(10),
                            observe_native(&observed),
                        )
                        .await
                        .unwrap_or(NativeState::Unknown);
                        let _ = sender
                            .send(Input::Recovered {
                                observed,
                                connection,
                                native,
                                look,
                            })
                            .await;
                    });
                } else if tick % LOOK_TICKS == 0
                    && window_ms > 0
                    && job.watched()
                    && !probing.contains(&job.request.id)
                    && !looking.contains(&job.request.id)
                {
                    let id = job.request.id.clone();
                    looking.insert(id.clone());
                    let sender = tx.clone();
                    let paths = paths.clone();
                    let observed = job.clone();
                    tokio::spawn(async move {
                        let look = look(&paths, &observed, started.elapsed().as_millis() as u64);
                        let _ = sender.send(Input::Looked { id, look }).await;
                    });
                }
            }
            let run_owners: Vec<_> = jobs
                .iter()
                .filter(|job| job.state == "run_phase")
                .filter_map(|job| job.child.clone())
                .collect();
            let mut capacity = Capacity {
                pressure: mode,
                legacy_active: jobs.iter().any(|job| job.state == "queued")
                    && legacy_owners(&paths, &store, &config)
                        .map_or(true, |owners| !owners.is_empty()),
                drained: store.drained()?,
                run_memory_mib: platform::process_memory(&run_owners),
                new_memory_mib: monitor
                    .headroom(&config)
                    .saturating_sub(crate::resources::promised_growth(&jobs, &resident)),
                resident_mib: resident.clone(),
                reason: monitor.signals.reason.clone(),
                now_ms: unix_ms(),
                limit: monitor.signals.limit,
                swap_growing: monitor.swap_growing(),
            };
            let connected = |job: &&Job| {
                job.state != "queued"
                    || (sessions.contains_key(&job.request.id)
                        && deferred
                            .get(&job.request.id)
                            .is_none_or(|time| tokio::time::Instant::now() >= *time))
            };
            let now_ms = capacity.now_ms;
            let candidates: Vec<_> = jobs.iter().filter(connected).cloned().collect();
            for sequence in scheduler::fast_lane(&candidates, &config, &capacity) {
                let job = jobs
                    .iter_mut()
                    .find(|job| job.sequence == sequence)
                    .expect("scheduler returned an existing sequence");
                let fresh_memory = capacity.fast_fresh_mib(&config, job);
                job.fast = FastLane::Checking {
                    queued: job.request.budget.clone(),
                };
                job.request.budget = config.fast_budget();
                job.judge_wait(None, now_ms);
                job.state = "preparing".into();
                store.save(job)?;
                capacity.new_memory_mib = capacity.new_memory_mib.saturating_sub(fresh_memory);
                if let Some((_, reply)) = sessions.get(&job.request.id) {
                    notify(
                        reply,
                        Event::Check {
                            budget: job.request.budget.clone(),
                        },
                    );
                }
                notices.remove(&job.request.id);
            }
            let limit = scheduler::admission_budget(&config, mode);
            let remaining_memory = limit.memory_mib.saturating_sub(capacity.run_memory_mib);
            if remaining_memory >= 256 && !jobs.iter().any(|job| job.holds_build_capacity()) {
                for job in jobs.iter_mut().filter(|job| {
                    job.state == "queued"
                        && job.metered()
                        && (!job.request.prepared
                            || (!job.request.budget.exclusive && job.request.command != "exec"))
                }) {
                    job.request.budget.memory_mib =
                        job.request.budget.memory_mib.min(remaining_memory);
                }
            }
            let candidates: Vec<_> = jobs.iter().filter(connected).cloned().collect();
            let mut profiled = candidates;
            scheduler::allocate_queued(&mut profiled, &config, &capacity);
            scheduler::raise_to_measured(&mut profiled, &config, &capacity, |lane| {
                lane_memory.needed_mib(lane)
            });
            scheduler::size_large(&mut profiled, &config, &capacity);
            for updated in profiled.iter().filter(|job| job.state == "queued") {
                if let Some(job) = jobs.iter_mut().find(|job| job.sequence == updated.sequence)
                    && job.request.budget != updated.request.budget
                {
                    job.request.budget = updated.request.budget.clone();
                }
            }
            for job in jobs.iter().filter(|job| {
                job.state == "queued"
                    && previous_budgets.get(&job.sequence) != Some(&job.request.budget)
            }) {
                store.save(job)?;
            }
            let candidates: Vec<_> = jobs.iter().filter(connected).cloned().collect();
            let grants = scheduler::grants(&candidates, &config, &capacity);
            record_passes(&store, &mut jobs, &grants.overtaken)?;
            for sequence in &grants.chosen {
                let job = jobs
                    .iter_mut()
                    .find(|job| job.sequence == *sequence)
                    .expect("scheduler returned an existing sequence");
                job.judge_wait(None, now_ms);
                job.started_at_ms = Some(now_ms);
                job.state = if job.request.prepared {
                    "starting"
                } else {
                    "preparing"
                }
                .into();
                store.save(job)?;
                if let Some((_, reply)) = sessions.get(&job.request.id) {
                    notify(
                        reply,
                        if job.request.prepared {
                            Event::Grant {
                                budget: job.request.budget.clone(),
                            }
                        } else {
                            Event::Prepare
                        },
                    );
                }
                notices.remove(&job.request.id);
            }
            let waiting: Vec<_> = jobs.iter().filter(|job| job.state == "queued").collect();
            let mut held_by = std::collections::BTreeMap::new();
            for job in waiting.iter() {
                let position = scheduler::queue_position(&jobs, job);
                let (kind, reason) =
                    scheduler::waiting(job, &jobs, &capacity, grants.holds.get(&job.sequence));
                *held_by.entry(kind).or_insert(0) += 1;
                let notice = (position, reason.clone());
                if notices.get(&job.request.id) != Some(&notice)
                    && let Some((_, reply)) = sessions.get(&job.request.id)
                {
                    notify(
                        reply,
                        Event::Queued {
                            position: notice.0,
                            reason: notice.1.clone(),
                        },
                    );
                    notices.insert(job.request.id.clone(), notice);
                }
                let wait = protocol::Wait {
                    position,
                    kind,
                    reason,
                    since_ms: 0,
                };
                let mut waiting = (*job).clone();
                if waiting.judge_wait(Some(wait), now_ms) {
                    store.save(&waiting)?;
                }
            }
            for job in jobs.iter().filter(|job| job.cancel && !job.terminal()) {
                if let Some((_, reply)) = sessions.get(&job.request.id) {
                    notify(reply, Event::Cancel);
                }
            }
            for job in jobs.iter().filter(|job| job.state == "running") {
                if let (Some(stall), Some((_, reply))) = (job.stall, sessions.get(&job.request.id))
                {
                    notify(reply, Event::Stalled { stall });
                }
            }
            store.trim()?;
            usage.observe(Observation {
                monotonic_ms: started.elapsed().as_millis() as u64,
                unix_ms: SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64,
                busy: jobs
                    .iter()
                    .any(|job| job.metered() && job.state == "running"),
                reserved_cpu_percent: jobs
                    .iter()
                    .filter(|job| job.holds_build_capacity())
                    .map(|job| f64::from(job.request.budget.cpu))
                    .sum::<f64>()
                    * 100.0
                    / f64::from(config.cpu_capacity),
                reserved_memory_percent: jobs
                    .iter()
                    .filter(|job| job.holds_build_capacity())
                    .map(|job| job.request.budget.memory_mib as f64)
                    .sum::<f64>()
                    * 100.0
                    / config.memory_capacity_mib as f64,
                host_cpu_percent: monitor.signals.sample.cpu_busy_percent,
                waiting: held_by,
            });
            if last_flush.elapsed() >= Duration::from_secs(1) {
                store.save_utilization(&usage)?;
                last_flush = Instant::now();
            }
        }
    }
    store.save_utilization(&usage)?;
    fs::remove_file(&paths.socket)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn handle(
    paths: &Paths,
    store: &Store,
    config: &Config,
    daemon: &Daemon,
    monitor: &Monitor,
    usage: &Utilization,
    reaped: u64,
    connection: u64,
    message: Message,
    reply: &mpsc::Sender<Event>,
    sessions: &mut HashMap<String, (u64, mpsc::Sender<Event>)>,
    connection_ids: &mut HashMap<u64, String>,
) -> Result<()> {
    match message {
        Message::Register { request } => {
            let _ = paths.lease(&request.id)?;
            if !platform::alive(&request.owner) {
                bail!("guardian is not alive");
            }
            let existing = store
                .jobs()?
                .into_iter()
                .find(|job| job.request.id == request.id);
            if existing.is_none()
                && (request.budget.cpu == 0
                    || request.budget.memory_mib == 0
                    || request.budget.cpu > config.cpu_capacity
                    || request.budget.memory_mib > config.memory_capacity_mib)
            {
                bail!("request budget does not fit coordinator capacity");
            }
            let job = store.register(request)?;
            connection_ids.insert(connection, job.request.id.clone());
            sessions.insert(job.request.id.clone(), (connection, reply.clone()));
            match job.state.as_str() {
                "preparing" if matches!(job.fast, FastLane::Checking { .. }) => notify(
                    reply,
                    Event::Check {
                        budget: job.request.budget.clone(),
                    },
                ),
                "preparing" => notify(reply, Event::Prepare),
                "starting" => notify(
                    reply,
                    Event::Grant {
                        budget: job.request.budget.clone(),
                    },
                ),
                "running" | "run_phase" => notify(reply, Event::Resume { state: job.state }),
                "finished" | "cancelled" => notify(
                    reply,
                    Event::Error {
                        message: "request has already finished".into(),
                    },
                ),
                // A queued request hears its position and real reason from the next tick.
                _ => {}
            }
        }
        Message::Control { operation, id } => match operation.as_str() {
            "status" => notify(
                reply,
                Event::Snapshot {
                    snapshot: Snapshot {
                        daemon: daemon.identity.clone(),
                        version: daemon.version.clone(),
                        executable: daemon.executable.clone(),
                        drained: store.drained()?,
                        pressure: monitor
                            .signals
                            .sample
                            .memory_pressure()
                            .map_or("unavailable", |level| level.name())
                            .into(),
                        constrained: matches!(
                            monitor.mode(),
                            Pressure::Constrained | Pressure::Overloaded
                        )
                        .then(|| scheduler::admission_budget(config, monitor.mode())),
                        held: monitor.mode() == Pressure::Held,
                        cpu_capacity: config.cpu_capacity,
                        memory_capacity_mib: config.memory_capacity_mib,
                        resources: Some(Box::new(monitor.signals.clone())),
                        utilization: usage.visible_hours(
                            SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64,
                        ),
                        legacy: legacy_owners(paths, store, config).unwrap_or_default(),
                        reaped,
                        jobs: {
                            let jobs = store.jobs()?;
                            let cutoff = jobs
                                .iter()
                                .filter(|job| job.terminal())
                                .rev()
                                .nth(19)
                                .map_or(0, |job| job.sequence);
                            jobs.into_iter()
                                .filter(|job| !job.terminal() || job.sequence >= cutoff)
                                .map(|mut job| {
                                    if job.state != "queued" {
                                        job.wait = None;
                                    }
                                    job
                                })
                                .collect()
                        },
                    },
                },
            ),
            "drain" => {
                store.set_drained(true)?;
                notify(reply, Event::Ack);
            }
            "track-legacy" => {
                let paths = serde_json::from_str(
                    id.as_deref()
                        .ok_or_else(|| anyhow::anyhow!("legacy paths required"))?,
                )?;
                store.track_legacy_shims(paths)?;
                notify(reply, Event::Ack);
            }
            "resume" => {
                store.set_drained(false)?;
                notify(reply, Event::Ack);
            }
            "cancel" => {
                let id = id.ok_or_else(|| anyhow::anyhow!("request ID is required"))?;
                let mut job = store
                    .jobs()?
                    .into_iter()
                    .find(|job| job.request.id == id)
                    .ok_or_else(|| anyhow::anyhow!("unknown request"))?;
                job.cancel = true;
                store.save(&job)?;
                notify(reply, Event::Ack);
            }
            _ => bail!("unknown control operation"),
        },
        other => {
            let id = connection_ids
                .get(&connection)
                .ok_or_else(|| anyhow::anyhow!("register a request first"))?;
            if sessions
                .get(id)
                .is_none_or(|(current, _)| *current != connection)
            {
                bail!("connection has been superseded");
            }
            let mut job = store
                .jobs()?
                .into_iter()
                .find(|job| &job.request.id == id)
                .ok_or_else(|| anyhow::anyhow!("unknown request"))?;
            if job.cancel
                && matches!(
                    other,
                    Message::Running { .. } | Message::Preparing { .. } | Message::RunPhase { .. }
                )
            {
                notify(reply, Event::Cancel);
                return Ok(());
            }
            let mut granted = None;
            let ownership = match &other {
                Message::Running { child, .. }
                | Message::Preparing { child }
                | Message::RunPhase { child } => Some(child.clone()),
                _ => None,
            };
            match other {
                Message::Prepared {
                    lane,
                    server,
                    budget,
                    up_to_date,
                } if job.state == "preparing" => {
                    if budget.cpu == 0
                        || budget.memory_mib == 0
                        || budget.cpu > config.cpu_capacity
                        || budget.memory_mib > config.memory_capacity_mib
                    {
                        bail!("prepared budget cannot fit");
                    }
                    job.request.lane = lane;
                    job.request.prepared = true;
                    job.server = server;
                    let admitting =
                        matches!(monitor.mode(), Pressure::Normal | Pressure::Overloaded)
                            && !store.drained()?
                            && legacy_owners(paths, store, config)
                                .is_ok_and(|owners| owners.is_empty());
                    match (&job.fast, up_to_date) {
                        (FastLane::Checking { .. }, Some(true)) if admitting => {
                            job.fast = FastLane::Admitted;
                            job.state = "starting".into();
                            granted = Some(job.request.budget.clone());
                        }
                        (FastLane::Checking { .. }, _) => {
                            job.fast = FastLane::Declined;
                            job.request.budget = budget;
                            job.state = "queued".into();
                        }
                        _ => {
                            job.request.budget = budget;
                            job.state = "queued".into();
                        }
                    }
                }
                Message::Preparing { child } if job.state == "preparing" => {
                    job.child = Some(child);
                }
                Message::Running { child, progress }
                    if matches!(job.state.as_str(), "starting" | "running") =>
                {
                    job.child = Some(child);
                    job.progress = progress;
                    job.state = "running".into();
                }
                Message::RunPhase { child }
                    if job.state == "running"
                        || (job.state == "run_phase" && job.child.as_ref() == Some(&child)) =>
                {
                    job.child = Some(child);
                    job.state = "run_phase".into();
                }
                Message::Finish {
                    code,
                    stopped,
                    reason,
                } => {
                    recovery::record_finish(&mut job, code, stopped, reason);
                }
                _ => bail!("invalid lifecycle transition from {}", job.state),
            }
            store.save(&job)?;
            if let Some(child) = ownership {
                notify(
                    reply,
                    Event::Owned {
                        child,
                        state: job.state.clone(),
                    },
                );
            } else {
                notify(reply, Event::Ack);
            }
            if let Some(budget) = granted {
                notify(reply, Event::Grant { budget });
            }
        }
    }
    Ok(())
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

fn record_passes(store: &Store, jobs: &mut [Job], overtaken: &[u64]) -> Result<()> {
    for sequence in overtaken {
        let job = jobs
            .iter_mut()
            .find(|job| job.sequence == *sequence)
            .expect("scheduler returned an existing sequence");
        job.passed += 1;
        store.save(job)?;
    }
    Ok(())
}

#[cfg_attr(not(any(test, feature = "test-fixtures")), allow(unused_variables))]
fn legacy_owners(paths: &Paths, store: &Store, config: &Config) -> Result<Vec<platform::Identity>> {
    #[cfg(any(test, feature = "test-fixtures"))]
    if paths.root.join("legacy-unreadable").exists() {
        bail!("legacy invocation arguments unavailable");
    }
    let mut owners = platform::legacy_invocations_for(&store.legacy_shims()?)?;
    owners.extend(
        config
            .legacy
            .iter()
            .filter(|owner| platform::alive(owner))
            .cloned(),
    );
    owners.sort_by_key(|owner| owner.pid);
    owners.dedup();
    Ok(owners)
}

#[cfg(test)]
mod tests {
    const MARGIN_MIB: u64 = 10240;

    #[test]
    fn a_full_state_disk_holds_builds_whatever_the_output_bases_have() {
        assert_eq!(
            disk_headroom(Some(STATE_FLOOR_MIB - 1), Some(1 << 20), MARGIN_MIB),
            Some(STATE_FLOOR_MIB - 1)
        );
    }

    #[test]
    fn a_state_disk_under_the_margin_does_not_hold_builds_writing_elsewhere() {
        assert_eq!(
            disk_headroom(Some(7_800), Some(800_000), MARGIN_MIB),
            Some(800_000)
        );
        assert_eq!(
            disk_headroom(Some(7_800), None, MARGIN_MIB),
            Some(MARGIN_MIB)
        );
    }

    #[test]
    fn an_output_base_under_the_margin_holds_builds() {
        let free = disk_headroom(Some(1 << 20), Some(MARGIN_MIB - 1), MARGIN_MIB);
        assert_eq!(free, Some(MARGIN_MIB - 1));
    }

    #[test]
    fn a_state_disk_without_a_reading_is_unavailable() {
        assert_eq!(disk_headroom(None, Some(1 << 20), MARGIN_MIB), None);
    }

    use super::*;
    use crate::{
        protocol::{Budget, Job, Request},
        resources::Monitor,
        utilization::Utilization,
    };

    #[test]
    fn disk_is_measured_on_the_output_base_of_every_job_still_in_play() {
        let fixture = Fixture::new();
        let nowhere = fixture._root.path().join("lane-not-created-yet");
        let mut live = fixture.job("live", "running");
        live.request.lane = "/dev".into();
        let mut done = fixture.job("done", "finished");
        done.request.lane = "/dev".into();
        let root = fixture._root.path();
        let beyond_any_disk = 1 << 40;
        let without_output_base = Some(beyond_any_disk);
        assert_eq!(
            free_disk_mib(root, &[done.clone()], beyond_any_disk),
            without_output_base
        );
        let measured = free_disk_mib(root, &[live.clone(), done], beyond_any_disk).unwrap();
        assert!(measured < beyond_any_disk);
        live.request.lane = nowhere.to_string_lossy().into_owned();
        assert_eq!(
            free_disk_mib(root, &[live], beyond_any_disk),
            without_output_base
        );
    }

    #[test]
    fn duplicate_orphans_do_not_protect_the_same_server_but_live_owners_do() {
        let fixture = Fixture::new();
        let mut first = fixture.job("first", "quarantined");
        let server = crate::protocol::NativeServer {
            identity: platform::Identity {
                pid: 1,
                birth: "old".into(),
            },
            output_base: "lane".into(),
            workspace: "workspace".into(),
            version: "8.4.2".into(),
        };
        first.server = Some(server.clone());
        let mut second = fixture.job("second", "quarantined");
        second.server = Some(server);
        assert!(!other_owner(&first, &[first.clone(), second.clone()]));
        second.request.owner = platform::current_identity().unwrap();
        assert!(other_owner(&first, &[first.clone(), second.clone()]));
        second.request.owner = first.request.owner.clone();
        second.child = Some(platform::current_identity().unwrap());
        assert!(other_owner(&first, &[first.clone(), second.clone()]));
        second.child = None;
        second.server = None;
        assert!(other_owner(&first, &[first.clone(), second]));
    }

    #[test]
    fn restart_discards_retirement_authority_and_preserves_terminal_diagnoses() {
        let fixture = Fixture::new();
        let mut orphan = fixture.job("intent", "quarantined");
        orphan.retiring_server = Some(orphan.request.owner.clone());
        fixture.store.save(&orphan).unwrap();
        let mut done = fixture.job("done", "finished");
        done.retiring_server = Some(done.request.owner.clone());
        done.reason = Some("exit=125; unresponsive orphan server exited".into());
        fixture.store.save(&done).unwrap();
        restore_retirements(&fixture.store).unwrap();
        let restored = fixture.stored("intent");
        assert_eq!(restored.state, "quarantined");
        assert!(restored.retiring_server.is_none());
        assert!(
            restored
                .reason
                .unwrap()
                .contains("rechecking native liveness")
        );
        assert_eq!(fixture.stored("done").reason, done.reason);
        assert!(fixture.stored("done").retiring_server.is_none());
    }

    #[tokio::test]
    async fn a_recovered_orphan_is_durably_failed_and_duplicate_results_do_not_change_it() {
        let fixture = Fixture::new();
        let observed = fixture.job("orphan", "quarantined");
        apply_recovery(
            &fixture.paths,
            &fixture.store,
            &observed,
            None,
            None,
            NativeState::Gone,
            Duration::ZERO,
            None,
        )
        .await
        .unwrap();
        let done = fixture.stored("orphan");
        assert_eq!(done.state, "finished");
        assert_eq!(done.code, Some(125));
        assert!(!done.holds_capacity());
        apply_recovery(
            &fixture.paths,
            &fixture.store,
            &observed,
            None,
            None,
            NativeState::Gone,
            Duration::ZERO,
            None,
        )
        .await
        .unwrap();
        assert_eq!(fixture.stored("orphan"), done);
    }

    #[tokio::test]
    async fn a_reconnected_guardian_or_changed_job_rejects_late_recovery() {
        let fixture = Fixture::new();
        let observed = fixture.job("late", "quarantined");
        apply_recovery(
            &fixture.paths,
            &fixture.store,
            &observed,
            Some(1),
            Some(2),
            NativeState::Idle,
            Duration::ZERO,
            None,
        )
        .await
        .unwrap();
        assert_eq!(fixture.stored("late"), observed);
        let mut changed = observed.clone();
        changed.child = Some(platform::current_identity().unwrap());
        fixture.store.save(&changed).unwrap();
        apply_recovery(
            &fixture.paths,
            &fixture.store,
            &observed,
            None,
            None,
            NativeState::Idle,
            Duration::ZERO,
            None,
        )
        .await
        .unwrap();
        assert_eq!(fixture.stored("late"), changed);
    }

    #[tokio::test]
    async fn a_persisted_completion_summary_supplies_the_known_exit_after_guardian_loss() {
        let fixture = Fixture::new();
        let observed = fixture.job("summary", "quarantined");
        let summary = crate::summary::Summary {
            id: "summary".into(),
            command: "build".into(),
            workspace: "workspace".into(),
            exit_code: 36,
            exit_name: None,
            reason: Some("disk full (No space left on device)".into()),
            queued_ms: 0,
            ran_ms: 0,
            targets_reported: false,
            failures: vec![],
            fast_lane: false,
            stall: None,
            ..Default::default()
        };
        crate::summary::save(&fixture.paths, &summary).unwrap();
        apply_recovery(
            &fixture.paths,
            &fixture.store,
            &observed,
            None,
            None,
            NativeState::Idle,
            Duration::ZERO,
            None,
        )
        .await
        .unwrap();
        let done = fixture.stored("summary");
        assert_eq!(done.code, Some(36));
        assert!(done.reason.unwrap().contains("disk full"));
    }

    struct Fixture {
        _root: tempfile::TempDir,
        paths: Paths,
        store: Store,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let paths = Paths {
                root: root.path().into(),
                config: root.path().join("config.toml"),
                socket: root.path().join("control.sock"),
                database: root.path().join("queue.sqlite3"),
            };
            let store = Store::open(&paths).unwrap();
            Self {
                _root: root,
                paths,
                store,
            }
        }
        fn job(&self, id: &str, state: &str) -> Job {
            let mut job = self
                .store
                .register(Request {
                    priority: Default::default(),
                    id: id.into(),
                    owner: platform::Identity {
                        pid: 1,
                        birth: "test".into(),
                    },
                    lane: "lane".into(),
                    command: "build".into(),
                    budget: Budget {
                        cpu: 1,
                        memory_mib: 512,
                        exclusive: false,
                        estimate: None,
                    },
                    prepared: true,
                    workspace: "workspace".into(),
                    fast_lane: false,
                    predicted_cheap: false,
                    predicted_wall_ms: None,
                })
                .unwrap();
            job.state = state.into();
            self.store.save(&job).unwrap();
            job
        }
        fn receipt(&self, id: &str) -> PathBuf {
            self.paths.root.join(format!("receipt-{id}"))
        }
        fn write_receipt(&self, id: &str, code: i32, stopped: bool) {
            platform::atomic_write(
                &self.receipt(id),
                &serde_json::to_vec(&(code, stopped)).unwrap(),
            )
            .unwrap();
        }
        fn stored(&self, id: &str) -> Job {
            self.store
                .jobs()
                .unwrap()
                .into_iter()
                .find(|job| job.request.id == id)
                .unwrap()
        }
        fn settle(&self) {
            settle_receipts(&self.paths, &self.store).unwrap();
        }
    }

    #[test]
    fn a_late_receipt_replaces_pending_recovery_with_the_completion_diagnosis() {
        for (code, pending, saved, expected) in [
            (
                36,
                "recovery pending: native server is busy",
                Some("disk full"),
                Some("disk full"),
            ),
            (0, "recovery pending: native server is busy", None, None),
            (
                36,
                "disk full; recovery pending: native server is busy",
                None,
                Some("disk full"),
            ),
        ] {
            let fixture = Fixture::new();
            let mut job = fixture.job("late-receipt", "quarantined");
            job.reason = Some(pending.into());
            fixture.store.save(&job).unwrap();
            crate::summary::save(
                &fixture.paths,
                &crate::summary::Summary {
                    id: job.request.id.clone(),
                    command: "build".into(),
                    workspace: "workspace".into(),
                    exit_code: code,
                    exit_name: None,
                    reason: saved.map(str::to_owned),
                    queued_ms: 0,
                    ran_ms: 0,
                    targets_reported: false,
                    failures: vec![],
                    fast_lane: false,
                    stall: None,
                    ..Default::default()
                },
            )
            .unwrap();
            fixture.write_receipt(&job.request.id, code, true);
            fixture.settle();
            let done = fixture.stored(&job.request.id);
            assert_eq!(done.state, "finished");
            assert_eq!(done.code, Some(code));
            assert_eq!(done.reason.as_deref(), expected);
        }
    }

    #[test]
    fn a_receipt_is_removed_after_finish_already_recorded_the_job() {
        let fixture = Fixture::new();
        let mut job = fixture.job("done", "running");
        fixture.write_receipt("done", 0, true);
        job.code = Some(0);
        job.state = "finished".into();
        fixture.store.save(&job).unwrap();
        fixture.settle();
        assert!(!fixture.receipt("done").exists());
        assert_eq!(fixture.stored("done").state, "finished");
        assert_eq!(fixture.stored("done").code, Some(0));
    }

    #[test]
    fn a_failed_job_receipt_quarantines_the_job_and_is_removed() {
        let fixture = Fixture::new();
        fixture.job("failed", "running");
        fixture.write_receipt("failed", 1, false);
        fixture.settle();
        assert!(!fixture.receipt("failed").exists());
        assert_eq!(fixture.stored("failed").state, "quarantined");
        assert_eq!(fixture.stored("failed").code, Some(1));
    }

    #[test]
    fn a_cancelled_job_keeps_its_state_and_its_late_receipt_is_removed() {
        let fixture = Fixture::new();
        fixture.job("cancelled", "cancelled");
        fixture.write_receipt("cancelled", 130, true);
        fixture.settle();
        assert!(!fixture.receipt("cancelled").exists());
        assert_eq!(fixture.stored("cancelled").state, "cancelled");
        assert_eq!(fixture.stored("cancelled").code, Some(130));
    }

    #[test]
    fn a_runner_that_died_before_finish_is_recorded_from_its_receipt() {
        let fixture = Fixture::new();
        fixture.job("crashed", "run_phase");
        fixture.write_receipt("crashed", 3, true);
        fixture.settle();
        assert!(!fixture.receipt("crashed").exists());
        assert_eq!(fixture.stored("crashed").state, "finished");
        assert_eq!(fixture.stored("crashed").code, Some(3));
    }

    #[test]
    fn a_restarted_coordinator_records_and_removes_pending_receipts() {
        let fixture = Fixture::new();
        fixture.job("running", "running");
        let mut finished = fixture.job("finished", "running");
        finished.state = "finished".into();
        finished.code = Some(0);
        fixture.store.save(&finished).unwrap();
        fixture.write_receipt("running", 0, true);
        fixture.write_receipt("finished", 0, true);
        let restarted = Store::open(&fixture.paths).unwrap();
        settle_receipts(&fixture.paths, &restarted).unwrap();
        assert!(!fixture.receipt("running").exists());
        assert!(!fixture.receipt("finished").exists());
        assert_eq!(fixture.stored("running").state, "finished");
    }

    #[test]
    fn receipts_of_jobs_the_store_no_longer_knows_are_pruned() {
        let fixture = Fixture::new();
        for index in 0..3 {
            fixture.write_receipt(&format!("trimmed-{index}"), 0, true);
        }
        fs::write(fixture.paths.root.join(".write-1"), b"partial").unwrap();
        fixture.settle();
        for index in 0..3 {
            assert!(!fixture.receipt(&format!("trimmed-{index}")).exists());
        }
        assert!(fixture.paths.root.join(".write-1").exists());
    }

    #[test]
    fn an_unreadable_receipt_of_a_running_job_is_kept() {
        let fixture = Fixture::new();
        fixture.job("running", "running");
        fs::write(fixture.receipt("running"), b"{").unwrap();
        fixture.settle();
        assert!(fixture.receipt("running").exists());
        assert_eq!(fixture.stored("running").state, "running");
    }

    fn deliver(fixture: &Fixture, config: &Config, id: &str, message: Message) -> Vec<Event> {
        deliver_under(fixture, config, &Monitor::default(), id, message)
    }

    fn deliver_under(
        fixture: &Fixture,
        config: &Config,
        monitor: &Monitor,
        id: &str,
        message: Message,
    ) -> Vec<Event> {
        let (reply, mut events) = mpsc::channel(8);
        let mut sessions = HashMap::from([(id.to_owned(), (1, reply.clone()))]);
        let mut connection_ids = HashMap::from([(1, id.to_owned())]);
        handle(
            &fixture.paths,
            &fixture.store,
            config,
            &Daemon::current().unwrap(),
            monitor,
            &Utilization::default(),
            0,
            1,
            message,
            &reply,
            &mut sessions,
            &mut connection_ids,
        )
        .unwrap();
        drop(reply);
        drop(sessions);
        let mut received = Vec::new();
        while let Ok(event) = events.try_recv() {
            received.push(event);
        }
        received
    }

    fn fast_config() -> Config {
        Config {
            cpu_capacity: 8,
            memory_capacity_mib: 16384,
            ..Config::default()
        }
    }

    fn checking(fixture: &Fixture, config: &Config, id: &str) -> Job {
        let mut job = fixture.job(id, "preparing");
        job.request.prepared = false;
        job.request.fast_lane = true;
        job.fast = FastLane::Checking {
            queued: job.request.budget.clone(),
        };
        job.request.budget = config.fast_budget();
        fixture.store.save(&job).unwrap();
        job
    }

    fn prepared(up_to_date: Option<bool>) -> Message {
        Message::Prepared {
            lane: "output-base".into(),
            server: None,
            budget: Budget {
                cpu: 4,
                memory_mib: 2048,
                exclusive: false,
                estimate: None,
            },
            up_to_date,
        }
    }

    #[test]
    fn an_up_to_date_check_starts_at_once_in_its_fast_lane_slot() {
        let fixture = Fixture::new();
        let config = fast_config();
        checking(&fixture, &config, "fresh");
        let events = deliver(&fixture, &config, "fresh", prepared(Some(true)));
        assert!(matches!(
            events.as_slice(),
            [Event::Ack, Event::Grant { budget }] if *budget == config.fast_budget()
        ));
        let job = fixture.stored("fresh");
        assert_eq!(job.state, "starting");
        assert_eq!(job.fast, FastLane::Admitted);
        assert_eq!(job.request.lane, "output-base");
        assert!(job.holds_fast_capacity() && !job.holds_build_capacity());
    }

    #[test]
    fn a_stale_check_returns_to_its_queue_position_with_its_own_budget() {
        let fixture = Fixture::new();
        let config = fast_config();
        let original = checking(&fixture, &config, "stale");
        for up_to_date in [Some(false), None] {
            let mut job = fixture.stored("stale");
            job.state = "preparing".into();
            job.fast = FastLane::Checking {
                queued: job.request.budget.clone(),
            };
            fixture.store.save(&job).unwrap();
            let events = deliver(&fixture, &config, "stale", prepared(up_to_date));
            assert!(matches!(events.as_slice(), [Event::Ack]));
            let job = fixture.stored("stale");
            assert_eq!(job.state, "queued");
            assert_eq!(job.sequence, original.sequence);
            assert_eq!(job.fast, FastLane::Declined);
            assert!(job.request.prepared);
            assert_eq!(job.request.budget.cpu, 4);
        }
    }

    #[test]
    fn the_times_a_job_was_passed_survive_in_the_store() {
        let fixture = Fixture::new();
        let job = checking(&fixture, &fast_config(), "passed");
        let sequence = job.sequence;
        let mut jobs = vec![job];
        record_passes(&fixture.store, &mut jobs, &[sequence, sequence]).unwrap();
        assert_eq!(fixture.stored("passed").passed, 2);
    }

    #[test]
    fn a_passed_check_waits_in_the_queue_once_admission_is_held_or_draining() {
        let fixture = Fixture::new();
        let config = fast_config();
        let mut pressured = Monitor::default();
        pressured.signals.limit = Some(crate::resources::Limit::PressureCritical);
        checking(&fixture, &config, "pressured");
        let events = deliver_under(
            &fixture,
            &config,
            &pressured,
            "pressured",
            prepared(Some(true)),
        );
        assert!(matches!(events.as_slice(), [Event::Ack]));
        assert_eq!(fixture.stored("pressured").fast, FastLane::Declined);

        checking(&fixture, &config, "drained");
        fixture.store.set_drained(true).unwrap();
        let events = deliver(&fixture, &config, "drained", prepared(Some(true)));
        assert!(matches!(events.as_slice(), [Event::Ack]));
        let job = fixture.stored("drained");
        assert_eq!(job.state, "queued");
        assert_eq!(job.fast, FastLane::Declined);
    }

    #[test]
    fn a_failed_legacy_discovery_queues_a_prepared_check_instead_of_failing_it() {
        let fixture = Fixture::new();
        let config = fast_config();
        let original = checking(&fixture, &config, "unreadable");
        fs::write(fixture.paths.root.join("legacy-unreadable"), b"").unwrap();
        let events = deliver(&fixture, &config, "unreadable", prepared(Some(true)));
        assert!(matches!(events.as_slice(), [Event::Ack]), "{events:?}");
        let job = fixture.stored("unreadable");
        assert_eq!(job.state, "queued");
        assert_eq!(job.sequence, original.sequence);
        assert_eq!(job.fast, FastLane::Declined);
        assert!(job.request.prepared);
        assert_eq!(job.request.lane, "output-base");
        assert!(!job.holds_fast_capacity() && !job.holds_build_capacity());
    }

    #[test]
    fn an_up_to_date_answer_without_a_fast_lane_check_never_skips_the_queue() {
        let fixture = Fixture::new();
        let config = fast_config();
        fixture.job("ordinary", "preparing");
        let events = deliver(&fixture, &config, "ordinary", prepared(Some(true)));
        assert!(matches!(events.as_slice(), [Event::Ack]));
        let job = fixture.stored("ordinary");
        assert_eq!(job.state, "queued");
        assert_eq!(job.fast, FastLane::Unchecked);
    }

    #[test]
    fn a_reconnecting_guardian_resumes_its_fast_lane_check() {
        let fixture = Fixture::new();
        let config = fast_config();
        let mut job = checking(&fixture, &config, "again");
        job.request.owner = platform::current_identity().unwrap();
        fixture.store.save(&job).unwrap();
        let events = deliver(
            &fixture,
            &config,
            "again",
            Message::Register {
                request: job.request,
            },
        );
        assert!(
            matches!(events.as_slice(), [Event::Check { budget }] if *budget == config.fast_budget())
        );
    }
}
