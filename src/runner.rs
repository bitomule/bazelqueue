#![forbid(unsafe_code)]
use crate::{
    bazel,
    config::{Config, Paths},
    coordinator, estimate, platform,
    protocol::{
        self, Admission, Budget, Estimate, Event, Message, NativeServer, Priority, Progress,
        Request,
    },
    stall::{self, Stall},
    summary,
};
use anyhow::{Context, Result, bail};
use std::{
    ffi::OsString,
    fs,
    io::IsTerminal,
    os::{
        fd::AsRawFd,
        unix::process::{CommandExt, ExitStatusExt},
    },
    path::PathBuf,
    process::{ExitStatus, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    process::Command,
    signal::unix::{SignalKind, signal},
    time::{sleep, timeout},
};

pub async fn frontend(
    backend: PathBuf,
    args: Vec<OsString>,
    generic: bool,
    priority: Option<Priority>,
) -> Result<ExitStatus> {
    let paths = Paths::discover()?;
    if std::env::var_os("BAZELQUEUE_ACTIVE").is_some() {
        bail!(
            "nested managed invocation while a parent holds a reservation; run it after the parent completes"
        );
    }
    if platform::same_executable(&backend, &std::env::current_exe()?.canonicalize()?) {
        bail!("backend resolves to bazelqueue itself");
    }
    let (parent, control) = std::os::unix::net::UnixStream::pair()?;
    let mut command = Command::new(crate::install::retained_executable(&paths)?);
    command
        .arg("_guardian")
        .arg(&backend)
        .arg(if generic { "generic" } else { "bazel" })
        .arg("--")
        .args(args)
        .env("BAZELQUEUE_HOME", &paths.root);
    if let Some(priority) = priority {
        command.env("BAZELQUEUE_PRIORITY", priority.as_str());
    }
    command
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    platform::inherit_control(command.as_std_mut(), control.as_raw_fd());
    let mut child = command.spawn()?;
    drop(control);
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut hangup = signal(SignalKind::hangup())?;
    let mut continuation = signal(SignalKind::from_raw(libc::SIGCONT))?;
    let result = loop {
        tokio::select! {
            result=child.wait()=>break result?,
            _=terminate.recv()=>if let Some(pid)=child.id() {platform::signal_pid(pid,libc::SIGTERM)},
            _=interrupt.recv()=>if let Some(pid)=child.id() {platform::signal_pid(pid,libc::SIGINT)},
        _=hangup.recv()=>if let Some(pid)=child.id() {platform::signal_pid(pid,libc::SIGHUP)},
        _=continuation.recv()=>if let Some(pid)=child.id() {platform::signal_pid(pid,libc::SIGCONT)},
        }
    };
    drop(parent);
    Ok(result)
}

async fn registration(paths: &Paths, request: &Request) -> Result<protocol::Framed<UnixStream>> {
    let mut stream = coordinator::ensure(paths).await?;
    protocol::send(
        &mut stream,
        &Message::Register {
            request: request.clone(),
        },
    )
    .await?;
    Ok(stream)
}

/// Notices must never abort a guardian whose caller closed its stderr.
macro_rules! report {
    ($($argument:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), $($argument)*);
    }};
}

/// Queue notices for one request. Off a terminal (agents, redirected logs) the
/// caller sees the first queue position and the start, not every change.
struct Notices {
    id: String,
    quiet: bool,
    verbose: bool,
    hint: bool,
    queued: Option<Instant>,
    fast_lane: bool,
    reason: Option<String>,
}

/// Waits an agent hears about again off a terminal: a full disk is the one wait an agent
/// would otherwise take for a hang.
fn about_disk(reason: &str) -> bool {
    reason.contains("disk")
}

/// Agents read this line in their captured output at the moment they would
/// otherwise start polling, whatever repository they work in.
const HINT: &str = "bazelqueue: this call exits when the build ends and then prints a `bazelqueue: finished` summary with each failure and its log; wait for it instead of polling status, pgrep or the log";

impl Notices {
    fn new(id: &str, reported: bool) -> Self {
        let mode = std::env::var("BAZELQUEUE_PROGRESS").unwrap_or_default();
        let verbose = mode == "verbose" || std::io::stderr().is_terminal();
        Self {
            id: id.to_owned(),
            quiet: mode == "quiet",
            verbose,
            hint: reported && !verbose,
            queued: None,
            fast_lane: false,
            reason: None,
        }
    }
    /// The one line a caller sees when its build stops and waits again.
    fn sent_back(&mut self) {
        self.queued = None;
        self.reason = None;
        if !self.quiet {
            report!(
                "bazelqueue: sent {} back to the queue: the Mac ran out of memory; this call keeps waiting and runs the build again, and Bazel's cache keeps the tests that already passed",
                self.id
            );
        }
    }
    fn lines(&mut self, event: &Event, now: Instant) -> Vec<String> {
        let line = match event {
            Event::Queued { position, reason } => {
                let previous = self.reason.replace(reason.clone());
                match self.queued {
                    None => {
                        self.queued = Some(now);
                        Some(format!(
                            "bazelqueue: queued {} at position {position} (waiting: {reason})",
                            self.id
                        ))
                    }
                    Some(_) if self.verbose => Some(format!(
                        "bazelqueue: position {position}; waiting: {reason}"
                    )),
                    Some(_)
                        if previous.as_deref() != Some(reason.as_str())
                            && (about_disk(reason)
                                || previous.as_deref().is_some_and(about_disk)) =>
                    {
                        Some(format!(
                            "bazelqueue: still queued {}; waiting: {reason}",
                            self.id
                        ))
                    }
                    Some(_) => None,
                }
            }
            Event::Grant { .. } if self.fast_lane => Some(format!(
                "bazelqueue: started {} at once: Bazel reports nothing to rebuild",
                self.id
            )),
            Event::Grant { .. } => Some(match self.queued {
                Some(since) => format!(
                    "bazelqueue: started {} after {} in queue",
                    self.id,
                    summary::duration(now.duration_since(since).as_millis() as u64)
                ),
                None => format!("bazelqueue: started {}", self.id),
            }),
            _ => None,
        };
        let mut lines: Vec<_> = line.filter(|_| !self.quiet).into_iter().collect();
        if !lines.is_empty() && std::mem::take(&mut self.hint) {
            lines.push(HINT.to_owned());
        }
        lines
    }
    fn show(&mut self, event: &Event) {
        for line in self.lines(event, Instant::now()) {
            report!("{line}");
        }
    }
}

/// What the end-of-run summary needs to know about a request.
struct Ledger {
    id: String,
    command: String,
    workspace: String,
    /// Since when the request waits: its registration, or its return to the queue.
    waiting_since: Instant,
    /// What it waited before it was sent back.
    waited: Duration,
    sent_back: u32,
    discarded: Duration,
    registered_at: SystemTime,
    targets: Vec<String>,
    flags: Vec<String>,
    granted: Option<Instant>,
    events: Option<(PathBuf, bool)>,
    report: bool,
    fast_lane: bool,
    stall: Option<Stall>,
    /// The output base Bazel named, where a full disk is measured.
    lane: Option<PathBuf>,
}

impl Ledger {
    /// Names the disk a build ran out of, with what it has free now.
    fn locate_disk_full(&self, reason: String) -> String {
        match &self.lane {
            Some(lane) if reason.starts_with("disk full") => {
                match platform::free_disk_mib([lane.as_path()]) {
                    Some(free) => format!(
                        "{reason} on the disk of {} ({free} MiB free); do not retry until space is freed",
                        lane.display()
                    ),
                    None => reason,
                }
            }
            _ => reason,
        }
    }
    fn summary(&self, code: i32, now: Instant) -> summary::Summary {
        let parsed = self.events.as_ref().and_then(|(path, owned)| {
            let written_by_this_run = fs::metadata(path)
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|modified| modified >= self.registered_at);
            let text = fs::read_to_string(path)
                .ok()
                .filter(|_| *owned || written_by_this_run);
            if *owned {
                let _ = fs::remove_file(path);
            }
            text.map(|text| summary::parse_events(&text))
        });
        summary::Summary {
            id: self.id.clone(),
            command: self.command.clone(),
            workspace: self.workspace.clone(),
            exit_code: code,
            targets_reported: parsed.is_some(),
            exit_name: self
                .stall
                .map(|_| stall::EXIT_NAME.to_owned())
                .or_else(|| parsed.as_ref().and_then(|events| events.exit_name.clone())),
            reason: self
                .stall
                .map(|stall| stall.reason())
                .or_else(|| parsed.as_ref().and_then(|events| events.reason.clone()))
                .map(|reason| self.locate_disk_full(reason)),
            tests_total: parsed.as_ref().map_or(0, |events| events.tests_total),
            tests_cached: parsed.as_ref().map_or(0, |events| events.tests_cached),
            failures: parsed.map(|events| events.failures).unwrap_or_default(),
            targets: self.targets.clone(),
            flags: self.flags.clone(),
            queued_ms: (self.waited
                + self
                    .granted
                    .unwrap_or(now)
                    .duration_since(self.waiting_since))
            .as_millis() as u64,
            ran_ms: self
                .granted
                .map_or(0, |granted| now.duration_since(granted).as_millis() as u64),
            fast_lane: self.fast_lane,
            stall: self.stall,
            sent_back: self.sent_back,
            sent_back_ran_ms: (self.sent_back > 0).then_some(self.discarded.as_millis() as u64),
        }
    }
    /// Starts the account again without losing what the stopped run took.
    fn send_back(&mut self, now: Instant) {
        if let Some(granted) = self.granted.take() {
            self.waited += granted.duration_since(self.waiting_since);
            self.discarded += now.duration_since(granted);
        }
        self.waiting_since = now;
        self.sent_back += 1;
        if let Some((path, true)) = self.events.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Bazel empties its event files when it starts again. Until then a reader must not find
/// the stopped run's `buildFinished`, which would read as the end of this call.
fn empty_event_files(files: &[PathBuf], written_since: SystemTime) {
    for path in files {
        let written_by_this_run = !path.starts_with("/dev")
            && fs::metadata(path).is_ok_and(|metadata| {
                metadata.is_file()
                    && metadata
                        .modified()
                        .is_ok_and(|modified| modified >= written_since)
            });
        if written_by_this_run
            && let Err(error) = fs::OpenOptions::new().write(true).truncate(true).open(path)
        {
            report!(
                "bazelqueue: {} still holds the events of the stopped run: {error}",
                path.display()
            );
        }
    }
}

/// Whether no Bazel server of the workspace is running a command.
async fn servers_idle(workspace: &str) -> bool {
    let outcome = async {
        for server in platform::bazel_servers(workspace)? {
            if !crate::native_server::idle(&server).await? {
                return Ok::<_, anyhow::Error>(false);
            }
        }
        Ok(true)
    };
    timeout(Duration::from_secs(4), outcome)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(false)
}

async fn owned_executor(
    backend: &PathBuf,
    args: Vec<OsString>,
    capture: bool,
    active: Option<&str>,
) -> Result<(tokio::process::Child, UnixStream, platform::Identity)> {
    let (permit, child_control) = std::os::unix::net::UnixStream::pair()?;
    permit.set_nonblocking(true)?;
    let mut command = Command::new(std::env::current_exe()?.canonicalize()?);
    command
        .arg("_executor")
        .arg(backend)
        .arg("--")
        .args(args)
        .stdin(if capture {
            Stdio::null()
        } else {
            Stdio::inherit()
        })
        .stdout(if capture {
            Stdio::piped()
        } else {
            Stdio::inherit()
        })
        .stderr(if capture {
            Stdio::null()
        } else {
            Stdio::inherit()
        });
    if let Some(active) = active {
        command.env("BAZELQUEUE_ACTIVE", active);
    } else {
        command.env_remove("BAZELQUEUE_ACTIVE");
    }
    command.as_std_mut().process_group(0);
    platform::inherit_control(command.as_std_mut(), child_control.as_raw_fd());
    let child = command.spawn()?;
    drop(child_control);
    let identity = platform::identity(child.id().context("executor has no PID")?)
        .context("executor identity unavailable")?;
    Ok((child, UnixStream::from_std(permit)?, identity))
}
async fn authorize(
    paths: &Paths,
    request: &Request,
    stream: &mut protocol::Framed<UnixStream>,
    child: &platform::Identity,
    state: &str,
    progress: Option<Progress>,
) -> Result<bool> {
    let message = match state {
        "preparing" => Message::Preparing {
            child: child.clone(),
        },
        "run_phase" => Message::RunPhase {
            child: child.clone(),
        },
        _ => Message::Running {
            child: child.clone(),
            progress,
        },
    };
    protocol::send(stream, &message).await?;
    loop {
        match protocol::receive::<_, Event>(stream).await {
            Ok(Event::Owned {
                child: ack,
                state: phase,
            }) if ack == *child && phase == state => return Ok(true),
            Ok(Event::Cancel) => return Ok(false),
            Ok(Event::Error { message }) => bail!("{message}"),
            Ok(_) => {}
            Err(_) => {
                *stream = registration(paths, request).await?;
                protocol::send(stream, &message).await?;
            }
        }
    }
}
enum Preparation {
    Ready(Option<NativeServer>),
    Busy,
    Cancelled,
}
async fn probe(
    paths: &Paths,
    request: &Request,
    stream: &mut protocol::Framed<UnixStream>,
    backend: &PathBuf,
    invocation: &bazel::Invocation,
) -> Result<Preparation> {
    let (mut child, mut permit, identity) = owned_executor(
        backend,
        bazel::probe_arguments(invocation),
        true,
        Some(&request.id),
    )
    .await?;
    if !authorize(paths, request, stream, &identity, "preparing", None).await? {
        drop(permit);
        child.wait().await?;
        return Ok(Preparation::Cancelled);
    }
    permit.write_all(b"G").await?;
    drop(permit);
    let mut stdout = child.stdout.take().context("probe stdout missing")?;
    let output = async {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).await?;
        Ok::<_, std::io::Error>(bytes)
    };
    let result = timeout(PREFLIGHT_TIMEOUT, output).await;
    if result.is_err() {
        let _ = platform::signal_group(identity.pid, libc::SIGINT);
        if timeout(Duration::from_secs(5), child.wait()).await.is_err() {
            let _ = platform::signal_group(identity.pid, libc::SIGKILL);
            child.wait().await?;
        }
        bail!("native preflight timed out");
    }
    let bytes = result??;
    let status = child.wait().await?;
    if status.code() == Some(9) {
        return Ok(Preparation::Busy);
    }
    if !status.success() {
        bail!("native preflight failed ({status})");
    }
    Ok(Preparation::Ready(bazel::parse_info(&bytes).and_then(
        |(base, pid)| {
            platform::identity(pid).map(|identity| NativeServer {
                identity,
                output_base: base.to_string_lossy().into_owned(),
                workspace: request.workspace.clone(),
                version: String::from_utf8_lossy(&bytes)
                    .lines()
                    .find_map(|line| line.strip_prefix("release: release "))
                    .unwrap_or("")
                    .to_owned(),
            })
        },
    )))
}

/// A cold server took over 15 seconds at load 30 and 20 at load 50. A preflight cut
/// sooner leaves its job unmanaged: no typed summary, and no server to recover.
const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(120);
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
const MEMORY_SAMPLE_INTERVAL: Duration = Duration::from_secs(2);

/// Asks Bazel, under the fast-lane reservation, whether the invocation would
/// execute anything. Only exit code 0 counts as up to date; any other result,
/// including a busy server or a timeout, sends the request to the queue. None
/// means the request was cancelled.
async fn up_to_date(
    paths: &Paths,
    request: &Request,
    stream: &mut protocol::Framed<UnixStream>,
    backend: &PathBuf,
    invocation: &bazel::Invocation,
    budget: &Budget,
    config: &Config,
) -> Result<Option<bool>> {
    let (mut child, mut permit, identity) = owned_executor(
        backend,
        bazel::check_arguments(invocation, budget, config),
        true,
        Some(&request.id),
    )
    .await?;
    if !authorize(paths, request, stream, &identity, "preparing", None).await? {
        drop(permit);
        child.wait().await?;
        return Ok(None);
    }
    permit.write_all(b"G").await?;
    drop(permit);
    let mut stdout = child.stdout.take().context("check stdout missing")?;
    let finished = async {
        tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await?;
        child.wait().await
    };
    match timeout(CHECK_TIMEOUT, finished).await {
        Ok(status) => Ok(Some(status?.code() == Some(0))),
        Err(_) => {
            let _ = platform::signal_group(identity.pid, libc::SIGINT);
            if timeout(Duration::from_secs(5), child.wait()).await.is_err() {
                let _ = platform::signal_group(identity.pid, libc::SIGKILL);
                child.wait().await?;
            }
            Ok(Some(false))
        }
    }
}

fn requested_priority() -> Priority {
    match std::env::var("BAZELQUEUE_PRIORITY") {
        Ok(value) if !value.trim().is_empty() => value.parse().unwrap_or_else(|message| {
            eprintln!("bazelqueue: BAZELQUEUE_PRIORITY ignored: {message}");
            Priority::Normal
        }),
        _ => Priority::Normal,
    }
}

pub async fn guardian(backend: PathBuf, args: Vec<OsString>, generic: bool) -> Result<ExitStatus> {
    let paths = Paths::discover()?;
    let config = Config::load(&paths)?;
    let owner = platform::current_identity()?;
    let id = format!(
        "{}-{}",
        owner.pid,
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
    );
    let _lease = platform::lease(&paths.lease(&id)?)?;
    let cwd = std::env::current_dir()?.canonicalize()?;
    let mut invocation = bazel::inspect(args, &cwd, &config);
    let command = if generic {
        "exec".to_owned()
    } else {
        invocation.queue_command().to_owned()
    };
    let immediate = protocol::admission(&command) == Admission::Immediate;
    let workspace = crate::config::workspace(&cwd);
    let estimate_key = estimate::key(&invocation, &workspace);
    let history = estimate::lookup(&paths.root, &estimate_key);
    let mut request = Request {
        priority: requested_priority(),
        id: id.clone(),
        owner,
        lane: workspace.to_string_lossy().into_owned(),
        command,
        budget: estimate::budget(&config, &invocation, &history)
            .filter(|_| !generic)
            .unwrap_or_else(|| initial_budget(&config, &invocation, generic)),
        prepared: generic || immediate || invocation.command_index.is_none(),
        workspace: workspace.to_string_lossy().into_owned(),
        fast_lane: !generic && config.fast_lane_slots > 0 && bazel::checkable(&invocation),
        predicted_cheap: false,
    };
    request.predicted_cheap = request.fast_lane && history.predicts_cheap();
    let mut frontend = UnixStream::from_std(platform::control_socket()?)?;
    let mut eof = [0_u8; 1];
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    let mut child_changes = signal(SignalKind::from_raw(libc::SIGCHLD))?;
    let mut continuation = signal(SignalKind::from_raw(libc::SIGCONT))?;
    let (targets, flags) = invocation
        .command_index
        .map(|index| summary::split_arguments(&invocation.args[index + 1..]))
        .unwrap_or_default();
    let mut ledger = Ledger {
        id: id.clone(),
        command: request.command.clone(),
        workspace: request.workspace.clone(),
        waiting_since: Instant::now(),
        waited: Duration::ZERO,
        sent_back: 0,
        discarded: Duration::ZERO,
        registered_at: SystemTime::now(),
        targets,
        flags,
        granted: None,
        events: None,
        report: !immediate,
        fast_lane: false,
        stall: None,
        lane: None,
    };
    let mut notices = Notices::new(&id, ledger.report);
    let mut stream = registration(&paths, &request).await?;
    let mut server = None;
    let mut hooks_ran = false;
    'queued: loop {
        let requested;
        loop {
            let event = tokio::select! {
                event=protocol::receive::<_,Event>(&mut stream)=>event,
                _=frontend.read(&mut eof)=>{finish(&paths,&ledger,130,true,&mut stream).await?;return Ok(ExitStatus::from_raw(libc::SIGINT));},
                _=interrupt.recv()=>{finish(&paths,&ledger,130,true,&mut stream).await?;return Ok(ExitStatus::from_raw(libc::SIGINT));},
                _=terminate.recv()=>{finish(&paths,&ledger,143,true,&mut stream).await?;return Ok(ExitStatus::from_raw(libc::SIGTERM));},
                _=hangup.recv()=>{finish(&paths,&ledger,129,true,&mut stream).await?;return Ok(ExitStatus::from_raw(libc::SIGHUP));},
            };
            let event = match event {
                Ok(event) => event,
                Err(_) => {
                    eprintln!("bazelqueue: reconnecting to coordinator");
                    stream = registration(&paths, &request).await?;
                    continue;
                }
            };
            notices.show(&event);
            match event {
                Event::Prepare | Event::Check { .. } => {
                    let check = match &event {
                        Event::Check { budget } => Some(budget.clone()),
                        _ => None,
                    };
                    if !run_hooks(
                        &config,
                        &paths,
                        &request,
                        &mut stream,
                        &mut frontend,
                        "preparing",
                    )
                    .await?
                    {
                        finish(&paths, &ledger, 130, true, &mut stream).await?;
                        return Ok(ExitStatus::from_raw(libc::SIGINT));
                    }
                    hooks_ran = true;
                    if !generic {
                        server = match probe(&paths, &request, &mut stream, &backend, &invocation)
                            .await
                        {
                            Ok(Preparation::Ready(server)) => server,
                            Ok(Preparation::Cancelled) => {
                                finish(&paths, &ledger, 130, true, &mut stream).await?;
                                return Ok(ExitStatus::from_raw(libc::SIGINT));
                            }
                            Ok(Preparation::Busy) => {
                                protocol::send(&mut stream, &Message::Defer).await?;
                                continue;
                            }
                            Err(_) => None,
                        };
                        if invocation.managed
                            && !server.as_ref().is_some_and(|server| {
                                matches!(server.version.as_str(), "8.4.2" | "9.2.0")
                            })
                        {
                            invocation.managed = false;
                            request.budget = config.budget(false);
                        }
                        if let Some(server) = &server {
                            request.lane = server.output_base.clone();
                            ledger.lane = Some(PathBuf::from(&server.output_base));
                        }
                    }
                    let up_to_date = if let Some(budget) = check {
                        if !invocation.managed || !bazel::checkable(&invocation) {
                            Some(false)
                        } else if request.predicted_cheap {
                            Some(true)
                        } else {
                            match up_to_date(
                                &paths,
                                &request,
                                &mut stream,
                                &backend,
                                &invocation,
                                &budget,
                                &config,
                            )
                            .await?
                            {
                                Some(passed) => Some(passed),
                                None => {
                                    finish(&paths, &ledger, 130, true, &mut stream).await?;
                                    return Ok(ExitStatus::from_raw(libc::SIGINT));
                                }
                            }
                        }
                    } else {
                        None
                    };
                    ledger.fast_lane = up_to_date == Some(true);
                    notices.fast_lane = ledger.fast_lane;
                    request.prepared = true;
                    request.budget = estimate::budget(&config, &invocation, &history)
                        .filter(|_| !generic)
                        .unwrap_or_else(|| {
                            config.request_budget(request.admission(), invocation.managed)
                        });
                    protocol::send(
                        &mut stream,
                        &Message::Prepared {
                            lane: request.lane.clone(),
                            server: server.clone(),
                            budget: request.budget.clone(),
                            up_to_date,
                        },
                    )
                    .await?;
                }
                Event::Grant { budget } => {
                    requested = std::mem::replace(&mut request.budget, budget);
                    ledger.granted = Some(Instant::now());
                    break;
                }
                Event::Cancel => {
                    finish(&paths, &ledger, 130, true, &mut stream).await?;
                    return Ok(ExitStatus::from_raw(libc::SIGINT));
                }
                Event::Error { message } => bail!("{message}"),
                // The coordinator has not recorded the return yet: it restarted, or this
                // notice crossed the answer.
                Event::Return { .. } | Event::Resume { .. } if ledger.sent_back > 0 => {
                    send_returned(&mut stream, &request.budget).await;
                }
                _ => {}
            }
        }
        if !hooks_ran
            && !run_hooks(
                &config,
                &paths,
                &request,
                &mut stream,
                &mut frontend,
                "running",
            )
            .await?
        {
            finish(&paths, &ledger, 130, true, &mut stream).await?;
            return Ok(ExitStatus::from_raw(libc::SIGINT));
        }
        hooks_ran = true;
        let run_directory = paths.root.join(format!("run-{id}"));
        if invocation.run {
            platform::private_directory(&run_directory)?;
        }
        let script = run_directory.join("execute");
        if !generic {
            ledger.events = match bazel::event_file(
                &invocation,
                &cwd,
                std::env::var_os("HOME")
                    .as_deref()
                    .map(std::path::Path::new),
            ) {
                bazel::EventFile::Owned => summary::events_location(&paths, &id)
                    .ok()
                    .map(|path| (path, true)),
                bazel::EventFile::Caller(path) => Some((path, false)),
                bazel::EventFile::Unavailable => None,
            };
        }
        let backend_args = if generic {
            invocation.args.clone()
        } else {
            let arguments = bazel::arguments(
                &invocation,
                &request.budget,
                &config,
                invocation.run.then_some(script.as_path()),
            );
            match &ledger.events {
                Some((path, true)) => bazel::with_event_file(arguments, path),
                _ => arguments,
            }
        };
        let measured = server
            .as_ref()
            .filter(|_| !generic && invocation.managed)
            .map(|server| (server.clone(), Instant::now()));
        let (mut child, mut permit, child_identity) =
            owned_executor(&backend, backend_args, false, Some(&id)).await?;
        let progress = (!generic).then(|| Progress {
            events: ledger.events.as_ref().map(|(path, _)| path.clone()),
            returnable: invocation.managed && !invocation.run && ledger.sent_back == 0,
        });
        if !authorize(
            &paths,
            &request,
            &mut stream,
            &child_identity,
            "running",
            progress.clone(),
        )
        .await?
        {
            drop(permit);
            child.wait().await?;
            finish(&paths, &ledger, 130, true, &mut stream).await?;
            return Ok(ExitStatus::from_raw(libc::SIGINT));
        }
        let terminal = platform::Terminal::handoff(child_identity.pid)?;
        permit.write_all(b"G").await?;
        drop(permit);
        let mut peak_memory_mib = 0;
        let mut memory_samples = tokio::time::interval(MEMORY_SAMPLE_INTERVAL);
        let mut cancelled = false;
        let mut returning = false;
        let mut cancellation_signal = libc::SIGINT;
        let mut cancellation_deadline = None;
        let status = loop {
            tokio::select! {
                result=child.wait()=>break result?,
                _=memory_samples.tick(),if measured.is_some()=>{
                    if let Some((server,_))=&measured {peak_memory_mib=peak_memory_mib.max(platform::process_memory(&[platform::current_server(server)]));}
                },
                _=child_changes.recv()=>{if platform::stopped(child_identity.pid)&& let Some(terminal)=&terminal {terminal.suspend_caller();}},
                _=continuation.recv()=>{if let Some(terminal)=&terminal {if terminal.caller_foreground() {terminal.foreground(child_identity.pid);}let _=platform::signal_group(child_identity.pid,libc::SIGCONT);}},
                event=protocol::receive::<_,Event>(&mut stream)=> {
                    match event {
                        Ok(Event::Cancel)=>{cancelled=true;let _=platform::signal_group(child_identity.pid,libc::SIGINT);},
                        Ok(Event::Stalled {stall})=>if ledger.stall.is_none() {ledger.stall=Some(stall);cancelled=true;let _=platform::signal_group(child_identity.pid,libc::SIGINT);},
                        Ok(Event::Return {..})=>if !returning && ledger.sent_back==0 {returning=true;let _=platform::signal_group(child_identity.pid,libc::SIGINT);},
                        Err(_)=>{
                            if let Ok(mut new)=registration(&paths,&request).await {
                                let _=protocol::send(&mut new,&Message::Running {child:child_identity.clone(),progress:progress.clone()}).await;
                                stream=new;
                            }else {sleep(Duration::from_millis(100)).await;}
                        },
                        _=>{},
                    }
                }
                _=frontend.read(&mut eof),if !cancelled=>{cancelled=true;let _=platform::signal_group(child_identity.pid,libc::SIGINT);},
                _=interrupt.recv()=>{cancelled=true;let _=platform::signal_group(child_identity.pid,libc::SIGINT);},
                _=terminate.recv()=>{cancelled=true;cancellation_signal=libc::SIGTERM;let _=platform::signal_group(child_identity.pid,libc::SIGTERM);},
                _=hangup.recv()=>{cancelled=true;cancellation_signal=libc::SIGHUP;let _=platform::signal_group(child_identity.pid,libc::SIGHUP);},
                _=sleep(Duration::from_millis(100)),if cancelled || returning=>{
                    let deadline=cancellation_deadline.get_or_insert_with(||tokio::time::Instant::now()+Duration::from_secs(10));
                    if tokio::time::Instant::now()>=*deadline {let _=platform::signal_group(child_identity.pid,libc::SIGKILL);}
                }
            }
        };
        drop(terminal);
        // A build that ended well before the interrupt reached it is done. Any other code may
        // come from the interrupt, and a real failure comes up again when the build does.
        if returning && !cancelled && !status.success() {
            let stopped = async {
                while !servers_idle(&request.workspace).await {
                    sleep(Duration::from_millis(250)).await;
                }
            };
            tokio::pin!(stopped);
            let ended = loop {
                tokio::select! {
                    _ = &mut stopped => break None,
                    event = protocol::receive::<_, Event>(&mut stream) => match event {
                        Ok(Event::Cancel) => break Some((130, libc::SIGINT)),
                        Ok(Event::Stalled { stall }) => {
                            ledger.stall = Some(stall);
                            break Some((stall::EXIT_CODE, stall::EXIT_CODE << 8));
                        }
                        Err(_) => match registration(&paths, &request).await {
                            Ok(new) => stream = new,
                            Err(_) => sleep(Duration::from_millis(100)).await,
                        },
                        _ => {}
                    },
                    _ = frontend.read(&mut eof) => break Some((130, libc::SIGINT)),
                    _ = interrupt.recv() => break Some((130, libc::SIGINT)),
                    _ = terminate.recv() => break Some((143, libc::SIGTERM)),
                    _ = hangup.recv() => break Some((129, libc::SIGHUP)),
                }
            };
            if let Some((code, status)) = ended {
                finish(&paths, &ledger, code, false, &mut stream).await?;
                return Ok(ExitStatus::from_raw(status));
            }
            empty_event_files(
                &bazel::caller_event_files(
                    &invocation,
                    &cwd,
                    std::env::var_os("HOME")
                        .as_deref()
                        .map(std::path::Path::new),
                ),
                ledger.registered_at,
            );
            ledger.send_back(Instant::now());
            notices.sent_back();
            request.budget = requested;
            if peak_memory_mib > 0 {
                request.budget.estimate = Some(Estimate {
                    cpu: request.budget.cpu,
                    memory_mib: peak_memory_mib,
                    measured_memory: true,
                });
            }
            send_returned(&mut stream, &request.budget).await;
            continue 'queued;
        }
        if !cancelled
            && !ledger.fast_lane
            && status.signal().is_none()
            && peak_memory_mib > 0
            && let Err(error) = estimate::record(&paths.root, &estimate_key, peak_memory_mib)
        {
            report!("bazelqueue: estimate not saved: {error:#}");
        }
        if !cancelled
            && status.signal().is_none()
            && let Some((_, started)) = &measured
            && let Err(error) =
                estimate::record_wall(&paths.root, &estimate_key, started.elapsed().as_secs_f64())
        {
            report!("bazelqueue: estimate not saved: {error:#}");
        }
        let stopped = if generic || (status.signal().is_none() && !cancelled) {
            true
        } else {
            servers_idle(&request.workspace).await
        };
        if invocation.run && status.success() && !cancelled {
            let (mut target, mut permit, target_identity) =
                owned_executor(&script, Vec::new(), false, None).await?;
            if !authorize(
                &paths,
                &request,
                &mut stream,
                &target_identity,
                "run_phase",
                None,
            )
            .await?
            {
                drop(permit);
                target.wait().await?;
                finish(&paths, &ledger, 130, true, &mut stream).await?;
                return Ok(ExitStatus::from_raw(libc::SIGINT));
            }
            let terminal = platform::Terminal::handoff(target_identity.pid)?;
            permit.write_all(b"G").await?;
            drop(permit);
            let target_status = loop {
                tokio::select! {
                    result=target.wait()=>break result?,
                _=child_changes.recv()=>{if platform::stopped(target_identity.pid)&& let Some(terminal)=&terminal {terminal.suspend_caller();}},
                _=continuation.recv()=>{if let Some(terminal)=&terminal {if terminal.caller_foreground() {terminal.foreground(target_identity.pid);}let _=platform::signal_group(target_identity.pid,libc::SIGCONT);}},
                    _=frontend.read(&mut eof)=>{let _=platform::signal_group(target_identity.pid,libc::SIGINT);},
                    _=terminate.recv()=>{let _=platform::signal_group(target_identity.pid,libc::SIGTERM);},
                    _=interrupt.recv()=>{let _=platform::signal_group(target_identity.pid,libc::SIGINT);},
                    event=protocol::receive::<_,Event>(&mut stream)=>match event {
                    Ok(Event::Cancel)=>{let _=platform::signal_group(target_identity.pid,libc::SIGINT);},
                    Err(_)=>{if let Ok(mut new)=registration(&paths,&request).await {let _=protocol::send(&mut new,&Message::RunPhase {child:target_identity.clone()}).await;stream=new;}else{sleep(Duration::from_millis(100)).await;}},
                    _=>{},
                },
                }
            };
            drop(terminal);
            let _ = fs::remove_dir_all(run_directory);
            finish(
                &paths,
                &ledger,
                target_status
                    .code()
                    .unwrap_or(128 + target_status.signal().unwrap_or(1)),
                stopped,
                &mut stream,
            )
            .await?;
            return Ok(target_status);
        }
        let code = if ledger.stall.is_some() {
            stall::EXIT_CODE
        } else {
            status.code().unwrap_or(128 + status.signal().unwrap_or(1))
        };
        finish(&paths, &ledger, code, stopped, &mut stream).await?;
        let _ = fs::remove_dir_all(run_directory);
        return Ok(if ledger.stall.is_some() {
            ExitStatus::from_raw(stall::EXIT_CODE << 8)
        } else if cancelled {
            ExitStatus::from_raw(cancellation_signal)
        } else {
            status
        });
    }
}

/// A message lost with its connection is sent again when the coordinator, once reconnected,
/// still takes the request for running.
async fn send_returned(stream: &mut protocol::Framed<UnixStream>, budget: &Budget) {
    let _ = protocol::send(
        stream,
        &Message::Returned {
            budget: budget.clone(),
        },
    )
    .await;
}

/// Blocks until a request ends and returns its summary. Without an id it follows
/// the newest build of the caller's workspace, preferring one still in progress.
pub async fn wait(
    paths: &Paths,
    id: Option<String>,
    cwd: &std::path::Path,
) -> Result<summary::Summary> {
    let mut target = id;
    loop {
        let Event::Snapshot { snapshot } = coordinator::control(paths, "status", None).await?
        else {
            bail!("coordinator returned no snapshot");
        };
        let id = match &target {
            Some(id) => id.clone(),
            None => {
                let workspace = crate::config::workspace(&cwd.canonicalize()?)
                    .to_string_lossy()
                    .into_owned();
                let mine: Vec<_> = snapshot
                    .jobs
                    .iter()
                    .filter(|job| {
                        job.request.workspace == workspace
                            && job.request.admission() != Admission::Immediate
                    })
                    .collect();
                let job = mine
                    .iter()
                    .filter(|job| !job.terminal())
                    .max_by_key(|job| job.sequence)
                    .or_else(|| mine.iter().max_by_key(|job| job.sequence))
                    .with_context(|| format!("no request from {workspace} in the queue"))?;
                target = Some(job.request.id.clone());
                job.request.id.clone()
            }
        };
        let job = snapshot.jobs.iter().find(|job| job.request.id == id);
        if job.is_none_or(|job| job.terminal()) {
            if let Some(mut summary) = summary::load(paths, &id)? {
                if let Some(job) = job.filter(|job| job.terminal()) {
                    if let Some(code) = job.code {
                        if code != summary.exit_code {
                            summary.exit_name = None;
                        }
                        summary.exit_code = code;
                    }
                    if job.reason.as_ref().is_some_and(|reason| {
                        reason != &format!("backend exited with code {}", summary.exit_code)
                    }) {
                        summary.reason = job.reason.clone();
                    }
                    if job.stall.is_some() {
                        summary.exit_name = Some(stall::EXIT_NAME.into());
                        summary.stall = job.stall;
                    }
                }
                return Ok(summary);
            }
            let job = job.with_context(|| format!("unknown request {id}"))?;
            return Ok(summary::Summary {
                id,
                command: job.request.command.clone(),
                workspace: job.request.workspace.clone(),
                exit_code: job.code.unwrap_or(130),
                exit_name: job
                    .stall
                    .map(|_| stall::EXIT_NAME.to_owned())
                    .or_else(|| (job.state == "cancelled").then(|| "CANCELLED".into())),
                reason: job.reason.clone(),
                queued_ms: 0,
                ran_ms: 0,
                targets_reported: false,
                failures: Vec::new(),
                fast_lane: false,
                stall: job.stall,
                ..Default::default()
            });
        }
        sleep(Duration::from_secs(1)).await;
    }
}

/// Hooks never widen a reservation: they run inside the request's own budget.
pub fn initial_budget(config: &Config, invocation: &bazel::Invocation, generic: bool) -> Budget {
    if generic {
        return config.budget(false);
    }
    config.request_budget(
        protocol::admission(invocation.queue_command()),
        invocation.managed,
    )
}

/// Hooks are not written to run concurrently with each other (a bazelrc mirror
/// sweeps its peers' staging files), so they take a host-wide hook lock. Only
/// the hooks wait for it; the reservation stays the request's own.
async fn hook_lock(
    paths: &Paths,
    request: &Request,
    stream: &mut protocol::Framed<UnixStream>,
    frontend: &mut UnixStream,
) -> Result<Option<fs::File>> {
    let path = paths.root.join("hooks.lock");
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    let mut eof = [0];
    let mut announced = false;
    loop {
        match platform::lock(&path) {
            Ok(file) => return Ok(Some(file)),
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::WouldBlock) => {}
            Err(error) => return Err(error),
        }
        if !announced {
            announced = true;
            if std::env::var("BAZELQUEUE_PROGRESS").as_deref() != Ok("quiet") {
                eprintln!("bazelqueue: waiting for another invocation's preflight hooks");
            }
        }
        tokio::select! {
            _=sleep(Duration::from_millis(25))=>{},
            _=frontend.read(&mut eof)=>return Ok(None),
            _=interrupt.recv()=>return Ok(None),
            _=terminate.recv()=>return Ok(None),
            _=hangup.recv()=>return Ok(None),
            event=protocol::receive::<_,Event>(stream)=>match event {
                Ok(Event::Cancel)=>return Ok(None),
                Err(_)=>*stream=registration(paths, request).await?,
                _=>{},
            },
        }
    }
}

async fn run_hooks(
    config: &Config,
    paths: &Paths,
    request: &Request,
    stream: &mut protocol::Framed<UnixStream>,
    frontend: &mut UnixStream,
    state: &str,
) -> Result<bool> {
    if config.hooks.is_empty() {
        return Ok(true);
    }
    let Some(_serial) = hook_lock(paths, request, stream, frontend).await? else {
        return Ok(false);
    };
    for hook in &config.hooks {
        let args = hook.arguments.iter().map(OsString::from).collect();
        let (mut child, mut permit, identity) =
            owned_executor(&hook.program, args, true, Some(&request.id)).await?;
        if !authorize(paths, request, stream, &identity, state, None).await? {
            drop(permit);
            child.wait().await?;
            return Ok(false);
        }
        permit.write_all(b"G").await?;
        drop(permit);
        let mut stdout = child.stdout.take().context("hook stdout missing")?;
        let output =
            tokio::spawn(async move { tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await });
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let mut hangup = signal(SignalKind::hangup())?;
        let mut eof = [0];
        let mut cancelled = false;
        let mut deadline = None;
        let status = loop {
            tokio::select! {
                result=child.wait()=>break result?,
                _=frontend.read(&mut eof), if !cancelled=>cancelled=true,
                _=interrupt.recv()=>cancelled=true,
                _=terminate.recv()=>cancelled=true,
                _=hangup.recv()=>cancelled=true,
                event=protocol::receive::<_,Event>(stream)=>match event {
                    Ok(Event::Cancel)=>cancelled=true,
                    Err(_)=>{*stream=registration(paths, request).await?; let message=if state=="preparing" {Message::Preparing {child:identity.clone()}} else {Message::Running {child:identity.clone(),progress:None}}; protocol::send(stream,&message).await?;},
                    _=>{},
                },
                _=sleep(Duration::from_millis(100)), if cancelled=>{},
            }
            if cancelled {
                let until = deadline
                    .get_or_insert_with(|| tokio::time::Instant::now() + Duration::from_secs(10));
                let signal = if tokio::time::Instant::now() >= *until {
                    libc::SIGKILL
                } else {
                    libc::SIGINT
                };
                let _ = platform::signal_group(identity.pid, signal);
            }
        };
        output.abort();
        if cancelled {
            let _ = platform::signal_group(identity.pid, libc::SIGKILL);
            return Ok(false);
        }
        if !status.success() {
            eprintln!(
                "bazelqueue: preflight hook failed: {}",
                hook.program.display()
            );
        }
    }
    Ok(true)
}

async fn finish(
    paths: &Paths,
    ledger: &Ledger,
    code: i32,
    stopped: bool,
    stream: &mut protocol::Framed<UnixStream>,
) -> Result<()> {
    let summary = ledger.summary(code, Instant::now());
    let location = summary::save(paths, &summary)
        .inspect_err(|error| report!("bazelqueue: summary not saved: {error:#}"))
        .ok();
    if let Some(destination) = std::env::var_os("BAZELQUEUE_SUMMARY")
        && let Err(error) = summary::copy_to(std::path::Path::new(&destination), &summary)
    {
        report!("bazelqueue: summary copy not written: {error:#}");
    }
    if ledger.report {
        for line in summary.lines(location.as_deref()) {
            report!("{line}");
        }
    }
    let receipt = platform::atomic_write(
        &paths.root.join(format!("receipt-{}", ledger.id)),
        &serde_json::to_vec(&(code, stopped))?,
    );
    send_finish(code, stopped, summary.reason, stream, receipt).await
}

/// The journal and the socket are independent completion paths. In particular,
/// ENOSPC writing a receipt must not suppress the lifecycle message.
async fn send_finish(
    code: i32,
    stopped: bool,
    mut reason: Option<String>,
    stream: &mut protocol::Framed<UnixStream>,
    receipt: Result<()>,
) -> Result<()> {
    if let Err(error) = &receipt {
        report!("bazelqueue: completion receipt not saved: {error:#}");
        if error.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.raw_os_error() == Some(libc::ENOSPC))
        }) {
            reason = Some("disk full writing completion receipt".into());
        }
    }
    let sent = protocol::send(
        stream,
        &Message::Finish {
            code,
            stopped,
            reason,
        },
    )
    .await;
    if receipt.is_err() { sent } else { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Hook;

    fn ledger(events: Option<(PathBuf, bool)>) -> Ledger {
        Ledger {
            id: "1-1".into(),
            command: "test".into(),
            workspace: "/w".into(),
            waiting_since: Instant::now(),
            waited: Duration::ZERO,
            sent_back: 0,
            discarded: Duration::ZERO,
            registered_at: SystemTime::now(),
            targets: vec!["//app:tests".into()],
            flags: vec!["--config ci".into()],
            granted: None,
            events,
            report: false,
            fast_lane: false,
            stall: None,
            lane: None,
        }
    }

    #[test]
    fn a_build_that_ran_out_of_space_names_the_disk_and_says_not_to_retry() {
        let directory = tempfile::tempdir().unwrap();
        let events = directory.path().join("events.json");
        fs::write(
            &events,
            r#"{"progress":{"stderr":"No space left on device"}}"#,
        )
        .unwrap();
        let ledger = Ledger {
            lane: Some(directory.path().to_owned()),
            ..ledger(Some((events, true)))
        };
        let reason = ledger.summary(36, Instant::now()).reason.unwrap();
        assert!(
            reason.starts_with(&format!(
                "disk full (No space left on device) on the disk of {} (",
                directory.path().display()
            )) && reason.ends_with("MiB free); do not retry until space is freed"),
            "{reason}"
        );
    }

    #[test]
    fn an_agent_hears_again_when_its_wait_turns_to_the_disk() {
        let mut agent = Notices {
            id: "7-2".into(),
            quiet: false,
            verbose: false,
            hint: false,
            queued: None,
            fast_lane: false,
            reason: None,
        };
        let start = Instant::now();
        let queued = |reason: &str| Event::Queued {
            position: 1,
            reason: reason.into(),
        };
        let mut printed = Vec::new();
        for reason in [
            "resource capacity",
            "workspace is busy",
            "low disk space",
            "disk almost full",
            "disk almost full",
            "resource capacity",
            "workspace is busy",
        ] {
            printed.extend(agent.lines(&queued(reason), start));
        }
        assert_eq!(
            printed,
            [
                "bazelqueue: queued 7-2 at position 1 (waiting: resource capacity)",
                "bazelqueue: still queued 7-2; waiting: low disk space",
                "bazelqueue: still queued 7-2; waiting: disk almost full",
                "bazelqueue: still queued 7-2; waiting: resource capacity",
            ]
        );
    }

    const FAILED_TEST: &str = r#"{"id":{"testSummary":{"label":"//app:tests"}},"testSummary":{"overallStatus":"FAILED"}}"#;

    #[test]
    fn a_summary_carries_the_invocation_and_what_a_caller_chosen_event_file_reported() {
        let directory = tempfile::tempdir().unwrap();
        let events = directory.path().join("bep.json");
        let ledger = ledger(Some((events.clone(), false)));
        fs::write(&events, FAILED_TEST).unwrap();
        let summary = ledger.summary(3, Instant::now());
        assert!(summary.targets_reported);
        assert_eq!(summary.targets, ["//app:tests"]);
        assert_eq!(summary.flags, ["--config ci"]);
        assert_eq!(summary.failures[0].label, "//app:tests");
        assert_eq!(summary.tests_total, 1);
        assert!(events.exists());
    }

    #[test]
    fn an_event_file_left_by_an_earlier_run_is_not_this_runs_result() {
        let directory = tempfile::tempdir().unwrap();
        let events = directory.path().join("bep.json");
        fs::write(&events, FAILED_TEST).unwrap();
        let mut ledger = ledger(Some((events, false)));
        ledger.registered_at = SystemTime::now() + Duration::from_secs(60);
        let summary = ledger.summary(0, Instant::now());
        assert!(!summary.targets_reported);
        assert!(summary.failures.is_empty());
    }

    #[tokio::test]
    async fn disk_full_writing_receipt_still_delivers_finish_with_original_exit() {
        let (sender, receiver) = UnixStream::pair().unwrap();
        let mut sender = protocol::Framed::new(sender);
        let mut receiver = protocol::Framed::new(receiver);
        send_finish(
            36,
            true,
            None,
            &mut sender,
            Err(std::io::Error::from_raw_os_error(libc::ENOSPC).into()),
        )
        .await
        .unwrap();
        assert!(
            matches!(protocol::receive::<_,Message>(&mut receiver).await.unwrap(),
            Message::Finish {code:36,stopped:true,reason:Some(reason)} if reason=="disk full writing completion receipt")
        );
    }

    #[tokio::test]
    async fn saved_receipt_survives_a_closed_completion_socket() {
        let (sender, receiver) = UnixStream::pair().unwrap();
        drop(receiver);
        send_finish(3, true, None, &mut protocol::Framed::new(sender), Ok(()))
            .await
            .unwrap();
    }
    #[test]
    fn off_a_terminal_a_queued_request_prints_its_first_position_and_its_start_only() {
        let queued = |position| Event::Queued {
            position,
            reason: "resource capacity".into(),
        };
        let grant = Event::Grant {
            budget: Config::default().budget(true),
        };
        let start = Instant::now();
        let mut agent = Notices {
            id: "7-1".into(),
            quiet: false,
            verbose: false,
            hint: true,
            queued: None,
            fast_lane: false,
            reason: None,
        };
        let mut printed = Vec::new();
        for (offset, event) in [queued(3), queued(2), queued(1), grant.clone()]
            .iter()
            .enumerate()
        {
            printed.extend(agent.lines(event, start + Duration::from_secs(64 * offset as u64)));
        }
        assert_eq!(
            printed,
            [
                "bazelqueue: queued 7-1 at position 3 (waiting: resource capacity)",
                HINT,
                "bazelqueue: started 7-1 after 3m12s in queue",
            ]
        );
        let mut terminal = Notices {
            verbose: true,
            queued: None,
            ..agent
        };
        assert_eq!(terminal.lines(&queued(2), start).len(), 1);
        assert_eq!(
            terminal.lines(&queued(1), start),
            ["bazelqueue: position 1; waiting: resource capacity"]
        );
        let mut quiet = Notices {
            quiet: true,
            queued: None,
            ..terminal
        };
        assert!(quiet.lines(&queued(1), start).is_empty());
        assert!(quiet.lines(&grant, start).is_empty());
        let mut immediate = Notices {
            quiet: false,
            queued: None,
            ..quiet
        };
        assert_eq!(immediate.lines(&grant, start), ["bazelqueue: started 7-1"]);
        let mut unqueued_agent = Notices {
            verbose: false,
            hint: true,
            queued: None,
            ..immediate
        };
        assert_eq!(
            unqueued_agent.lines(&grant, start),
            ["bazelqueue: started 7-1", HINT]
        );
    }
    #[test]
    fn hooks_do_not_turn_requests_into_whole_machine_reservations() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join(".bazelversion"), "8.4.2").unwrap();
        let config = Config {
            cpu_capacity: 8,
            memory_capacity_mib: 8192,
            action_memory_mib: Some(2048),
            hooks: vec![Hook {
                program: "/usr/bin/true".into(),
                arguments: Vec::new(),
            }],
            ..Config::default()
        };
        for (args, cpu) in [
            (vec!["test", "//:x"], 8),
            (vec!["info", "execution_root"], 1),
            (vec!["clean", "--expunge"], 1),
        ] {
            let invocation = bazel::inspect(
                args.into_iter().map(OsString::from).collect(),
                root.path(),
                &config,
            );
            let budget = initial_budget(&config, &invocation, false);
            assert!(!budget.exclusive, "{:?}", invocation.command);
            assert_eq!(budget.cpu, cpu, "{:?}", invocation.command);
        }
    }
}
