#![cfg(feature = "test-fixtures")]
use bazelqueue::{
    brake::{Cause, SentBack},
    config::{Config, Paths},
    coordinator,
    platform::{self, Identity},
    protocol::{Event, Priority, Snapshot},
    resources::Limit,
    stall::{Fingerprint, Reading},
};
use std::{
    cell::RefCell,
    ffi::OsString,
    fs,
    io::{Read, Write},
    os::unix::{
        ffi::OsStringExt,
        net::{UnixListener, UnixStream},
        process::ExitStatusExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use tempfile::TempDir;

mod common;

/// A failure bound, never a wait: it outlasts the guardian's 120-second preflight.
const START_DEADLINE: Duration = Duration::from_secs(150);

struct Harness {
    root: TempDir,
    sockets: TempDir,
    paths: Paths,
    daemon: Child,
    children: Vec<Child>,
    seen: RefCell<Seen>,
}
/// Processes the harness launched indirectly (guardians, executors, relaunched
/// coordinators); it must outlive them all before the state directory goes.
#[derive(Default)]
struct Seen {
    guardians: Vec<Identity>,
    groups: Vec<Identity>,
    daemons: Vec<Identity>,
}

/// A failed assertion must not leave this test's native server/guardian stopped.
struct ResumeOnDrop(Identity);
impl Drop for ResumeOnDrop {
    fn drop(&mut self) {
        let _ = platform::signal_verified(&self.0, libc::SIGCONT);
    }
}
impl Seen {
    fn record(&mut self, snapshot: &Snapshot) {
        fn add(list: &mut Vec<Identity>, identity: &Identity) {
            if !list.contains(identity) {
                list.push(identity.clone());
            }
        }
        add(&mut self.daemons, &snapshot.daemon);
        for job in &snapshot.jobs {
            add(&mut self.guardians, &job.request.owner);
            if let Some(child) = &job.child {
                add(&mut self.groups, child);
            }
        }
    }
}
impl Harness {
    fn new(parallel: usize) -> Self {
        Self::with_coordinator(parallel, None)
    }
    fn with_coordinator(parallel: usize, fixture: Option<&str>) -> Self {
        Self::seeded(parallel, fixture, |_| {})
    }
    fn seeded(parallel: usize, fixture: Option<&str>, before_start: impl FnOnce(&Path)) -> Self {
        let root = common::scratch("bqe-");
        let sockets = common::sockets();
        let state = root.path().join("state");
        fs::create_dir(&state).unwrap();
        fs::write(state.join("pressure"), "1").unwrap();
        // The pressure fixture leaves all of it free, so `parallel` Bazel servers fit at once.
        let memory = 1536 * parallel as u64 + 512;
        let paths = Paths {
            root: state.clone(),
            config: state.join("config.toml"),
            database: state.join("queue.sqlite3"),
            socket: sockets.path().join("control.sock"),
        };
        Config {
            backend: PathBuf::from(env!("CARGO_BIN_EXE_fixture-backend")),
            cpu_capacity: 8,
            memory_capacity_mib: memory,
            action_memory_mib: Some(2048),
            ..Config::default()
        }
        .save(&paths)
        .unwrap();
        before_start(&state);
        let mut daemon = Command::new(env!("CARGO_BIN_EXE_bazelqueue"));
        daemon
            .args(["daemon", "run"])
            .env("BAZELQUEUE_HOME", &state)
            .env("BAZELQUEUE_SOCKET", &paths.socket)
            .env("HOME", root.path())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if let Some(fixture) = fixture {
            daemon.env("BAZELQUEUE_FIXTURE_COORDINATOR", fixture);
        }
        let daemon = daemon.spawn().unwrap();
        let mut harness = Self {
            root,
            sockets,
            paths,
            daemon,
            children: Vec::new(),
            seen: RefCell::default(),
        };
        harness.wait(|snapshot| snapshot.daemon.pid != 0);
        harness
    }
    fn snapshot(&self) -> Option<Snapshot> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        match runtime.block_on(async {
            let mut stream = coordinator::connect(&self.paths).await?;
            bazelqueue::protocol::send(
                &mut stream,
                &bazelqueue::protocol::Message::Control {
                    operation: "status".into(),
                    id: None,
                },
            )
            .await?;
            bazelqueue::protocol::receive::<_, Event>(&mut stream).await
        }) {
            Ok(Event::Snapshot { snapshot }) => {
                self.seen.borrow_mut().record(&snapshot);
                Some(snapshot)
            }
            _ => None,
        }
    }
    fn wait(&mut self, predicate: impl Fn(&Snapshot) -> bool) -> Snapshot {
        let deadline = Instant::now() + START_DEADLINE;
        loop {
            if let Some(snapshot) = self.snapshot()
                && predicate(&snapshot)
            {
                return snapshot;
            }
            assert!(
                Instant::now() < deadline,
                "condition timed out; daemon log/status: {:?}",
                self.snapshot()
            );
            std::thread::yield_now();
        }
    }
    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_bazelqueue"));
        command
            .env("BAZELQUEUE_HOME", &self.paths.root)
            .env("BAZELQUEUE_SOCKET", &self.paths.socket)
            .env("HOME", self.root.path())
            .current_dir(self.root.path());
        command
    }
    fn spawn_hold(&mut self, label: &str) -> UnixListener {
        self.spawn_hold_as(label, None)
    }
    fn spawn_hold_as(&mut self, label: &str, release: Option<&str>) -> UnixListener {
        self.spawn_hold_with(label, release, &[], &[])
    }
    fn spawn_hold_with(
        &mut self,
        label: &str,
        release: Option<&str>,
        flags: &[&str],
        environment: &[(&str, &str)],
    ) -> UnixListener {
        let lane = self.root.path().join(label);
        fs::create_dir_all(&lane).unwrap();
        fs::write(lane.join("WORKSPACE.bazel"), "").unwrap();
        let listener =
            UnixListener::bind(self.sockets.path().join(format!("{label}.sock"))).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut command = self.command();
        if let Some(release) = release {
            command.env("BAZELQUEUE_FIXTURE_COORDINATOR", release);
        }
        let child = command
            .envs(environment.iter().copied())
            .arg("exec")
            .args(flags)
            .args(["--", env!("CARGO_BIN_EXE_fixture-backend"), "hold"])
            .arg(listener.local_addr().unwrap().as_pathname().unwrap())
            .current_dir(lane)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        self.children.push(child);
        listener
    }
    fn accepted(listener: &UnixListener) -> UnixStream {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + START_DEADLINE;
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    let mut ready = [0];
                    stream.read_exact(&mut ready).unwrap();
                    assert_eq!(&ready, b"R");
                    return stream;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "backend never started");
                    std::thread::yield_now();
                }
                Err(error) => panic!("{error}"),
            }
        }
    }
}
fn settle<'a>(processes: impl IntoIterator<Item = &'a Identity>) {
    let deadline = Instant::now() + Duration::from_secs(10);
    for process in processes {
        while platform::alive(process) {
            if Instant::now() >= deadline {
                assert!(
                    std::thread::panicking(),
                    "process {} outlived the harness",
                    process.pid
                );
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
fn stop(seen: &Seen) {
    for group in &seen.groups {
        if platform::alive(group) {
            let _ = platform::signal_group(group.pid, libc::SIGKILL);
        }
    }
    for guardian in &seen.guardians {
        if platform::alive(guardian) {
            platform::signal_pid(guardian.pid, libc::SIGKILL);
        }
    }
}
impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self.snapshot();
        stop(&self.seen.borrow());
        let deadline = Instant::now() + Duration::from_secs(5);
        for child in &mut self.children {
            if matches!(child.try_wait(), Ok(None)) {
                platform::signal_pid(child.id(), libc::SIGTERM);
            }
        }
        for child in &mut self.children {
            while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = self.snapshot();
        let seen = self.seen.take();
        stop(&seen);
        settle(seen.guardians.iter().chain(&seen.groups));
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        for daemon in &seen.daemons {
            if platform::alive(daemon) {
                platform::signal_pid(daemon.pid, libc::SIGKILL);
            }
        }
        settle(&seen.daemons);
    }
}

#[test]
fn queue_positions_and_fifo_follow_actual_backend_completion() {
    let mut harness = Harness::new(1);
    let first = harness.spawn_hold("first");
    let mut running = Harness::accepted(&first);
    let second = harness.spawn_hold("second");
    harness.wait(|s| s.jobs.iter().filter(|job| job.state == "queued").count() == 1);
    let third = harness.spawn_hold("third");
    let snapshot = harness.wait(|s| s.jobs.iter().filter(|job| job.state == "queued").count() == 2);
    assert_eq!(
        snapshot
            .jobs
            .iter()
            .filter(|job| job.state == "running")
            .count(),
        1
    );
    assert!(second.accept().is_err());
    running.write_all(b"F").unwrap();
    let mut next = Harness::accepted(&second);
    assert!(third.accept().is_err());
    next.write_all(b"F").unwrap();
    let mut last = Harness::accepted(&third);
    last.write_all(b"F").unwrap();
    for child in &mut harness.children {
        assert!(child.wait().unwrap().success());
        let mut error = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut error)
            .unwrap();
        assert!(error.contains("bazelqueue:"));
    }
    let snapshot = harness.wait(|s| {
        s.jobs.iter().filter(|job| job.state == "finished").count() == 3
            && !bazelqueue::utilization::Day::of(&s.utilization)
                .waited_ms
                .is_empty()
    });
    let held: Vec<bool> = snapshot
        .jobs
        .iter()
        .map(|job| job.waited_ms.is_empty())
        .collect();
    assert_eq!(held, [true, false, false]);
}

#[test]
fn high_priority_builds_overtake_queued_normal_ones_and_status_shows_it() {
    let mut harness = Harness::new(1);
    let first = harness.spawn_hold("first");
    let mut running = Harness::accepted(&first);
    let second = harness.spawn_hold("second");
    harness.wait(|s| s.jobs.iter().filter(|job| job.state == "queued").count() == 1);
    let low = harness.spawn_hold_with("low", None, &[], &[("BAZELQUEUE_PRIORITY", "low")]);
    harness.wait(|s| s.jobs.iter().filter(|job| job.state == "queued").count() == 2);
    let third = harness.spawn_hold("third");
    harness.wait(|s| s.jobs.iter().filter(|job| job.state == "queued").count() == 3);
    let high = harness.spawn_hold_with(
        "high",
        None,
        &["--priority", "high"],
        &[("BAZELQUEUE_PRIORITY", "low")],
    );
    let snapshot = harness.wait(|s| s.jobs.iter().filter(|job| job.state == "queued").count() == 4);
    let priorities: Vec<_> = snapshot
        .jobs
        .iter()
        .filter(|job| job.state == "queued")
        .map(|job| job.request.priority)
        .collect();
    assert_eq!(
        priorities,
        vec![
            Priority::Normal,
            Priority::Low,
            Priority::Normal,
            Priority::High
        ]
    );
    let status = harness.command().arg("status").output().unwrap();
    let status = String::from_utf8(status.stdout).unwrap();
    assert!(status.contains("priority=high"), "{status}");
    assert!(status.contains("priority=low"), "{status}");
    let json = harness
        .command()
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert!(
        String::from_utf8(json.stdout)
            .unwrap()
            .contains(r#""priority":"high""#)
    );
    running.write_all(b"F").unwrap();
    for listener in [&high, &second, &third, &low] {
        let mut next = Harness::accepted(listener);
        next.write_all(b"F").unwrap();
    }
    for child in &mut harness.children {
        assert!(child.wait().unwrap().success());
    }
}

#[test]
fn parallel_admission_never_exceeds_capacity() {
    let mut harness = Harness::new(2);
    let first = harness.spawn_hold("a");
    let mut a = Harness::accepted(&first);
    let second = harness.spawn_hold("b");
    let mut b = Harness::accepted(&second);
    let third = harness.spawn_hold("c");
    let snapshot = harness.wait(|s| s.jobs.iter().filter(|job| job.state == "queued").count() == 1);
    assert!(
        snapshot
            .jobs
            .iter()
            .all(|job| (job.request.budget.cpu, job.request.budget.memory_mib) == (8, 1536))
    );
    a.write_all(b"F").unwrap();
    let mut c = Harness::accepted(&third);
    b.write_all(b"F").unwrap();
    c.write_all(b"F").unwrap();
}

#[test]
fn frontend_death_cancels_backend_and_releases_only_after_exit() {
    let mut harness = Harness::new(1);
    let first = harness.spawn_hold("a");
    let _running = Harness::accepted(&first);
    let second = harness.spawn_hold("b");
    harness.wait(|s| s.jobs.iter().any(|job| job.state == "queued"));
    harness.children[0].kill().unwrap();
    harness.children[0].wait().unwrap();
    let mut running = Harness::accepted(&second);
    running.write_all(b"F").unwrap();
    let snapshot = harness.wait(|s| s.jobs.iter().any(|job| job.code == Some(130)));
    assert!(
        snapshot
            .jobs
            .iter()
            .any(|job| job.code == Some(130) && job.terminal())
    );
}

#[test]
fn coordinator_restart_does_not_spawn_a_second_backend() {
    let mut harness = Harness::new(1);
    let first = harness.spawn_hold("a");
    let mut running = Harness::accepted(&first);
    harness.daemon.kill().unwrap();
    harness.daemon.wait().unwrap();
    let snapshot = harness.wait(|s| s.jobs.iter().any(|job| job.state == "running"));
    assert_eq!(snapshot.jobs.len(), 1);
    let second = harness.spawn_hold("b");
    harness.wait(|s| s.jobs.iter().any(|job| job.state == "queued"));
    running.write_all(b"F").unwrap();
    let mut next = Harness::accepted(&second);
    next.write_all(b"F").unwrap();
}

#[test]
fn guardian_death_quarantines_a_still_running_child() {
    let mut harness = Harness::new(1);
    let first = harness.spawn_hold("a");
    let mut running = Harness::accepted(&first);
    let active = harness.wait(|s| s.jobs.iter().any(|job| job.state == "running"));
    let guardian = active.jobs[0].request.owner.pid;
    platform::signal_pid(guardian, libc::SIGKILL);
    harness.wait(|s| s.jobs[0].state == "quarantined");
    let second = harness.spawn_hold("b");
    let snapshot = harness.wait(|s| s.jobs.iter().any(|job| job.state == "queued"));
    assert_eq!(snapshot.jobs[0].state, "quarantined");
    running.write_all(b"F").unwrap();
    let mut next = Harness::accepted(&second);
    next.write_all(b"F").unwrap();
}

/// Rewrites the identity recorded for the queued job, as the coordinator would find it.
fn rewrite_queued_owner(harness: &mut Harness, rewrite: impl Fn(&str) -> String) -> String {
    let snapshot = harness.wait(|s| {
        s.jobs
            .iter()
            .any(|job| job.state == "queued" && job.wait.is_some())
    });
    let id = snapshot
        .jobs
        .iter()
        .find(|job| job.state == "queued")
        .unwrap()
        .request
        .id
        .clone();
    let store = bazelqueue::store::Store::open(&harness.paths).unwrap();
    let mut job = store
        .jobs()
        .unwrap()
        .into_iter()
        .find(|job| job.request.id == id)
        .unwrap();
    job.request.owner.birth = rewrite(&job.request.owner.birth);
    store.save(&job).unwrap();
    id
}

#[cfg(target_os = "macos")]
#[test]
fn a_clock_adjustment_that_moves_the_boot_second_keeps_a_queued_build() {
    let mut harness = Harness::new(1);
    let first = harness.spawn_hold("first");
    let mut running = Harness::accepted(&first);
    let next = harness.spawn_hold("next");
    let id = rewrite_queued_owner(&mut harness, |birth| {
        let (boot, start) = birth.split_once(':').unwrap();
        format!("{}:{start}", boot.parse::<u64>().unwrap() - 1)
    });
    running.write_all(b"F").unwrap();
    let mut next = Harness::accepted(&next);
    next.write_all(b"F").unwrap();
    let snapshot = harness.wait(|s| {
        s.jobs
            .iter()
            .any(|job| job.request.id == id && job.terminal())
    });
    let job = snapshot.jobs.iter().find(|job| job.request.id == id);
    assert_eq!(job.unwrap().state, "finished");
}

#[test]
fn a_connected_guardian_taken_for_dead_fails_instead_of_waiting_forever() {
    let mut harness = Harness::new(1);
    let first = harness.spawn_hold("first");
    let mut running = Harness::accepted(&first);
    let next = harness.spawn_hold("next");
    rewrite_queued_owner(&mut harness, |_| "another process".into());
    let deadline = Instant::now() + START_DEADLINE;
    let mut waiting = harness.children.pop().unwrap();
    let status = loop {
        if let Some(status) = waiting.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            harness.children.push(waiting);
            panic!("the request still waits for a grant that cannot come");
        }
        std::thread::yield_now();
    };
    assert_eq!(status.code(), Some(125));
    let mut error = String::new();
    waiting
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut error)
        .unwrap();
    assert!(
        error.contains("guardian disappeared while queued"),
        "{error}"
    );
    assert!(next.accept().is_err());
    running.write_all(b"F").unwrap();
}

fn lease_files(paths: &Paths) -> Vec<String> {
    match fs::read_dir(paths.root.join("leases")) {
        Ok(entries) => entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect(),
        Err(_) => Vec::new(),
    }
}

#[test]
fn a_finished_request_leaves_no_lease_file() {
    let harness = Harness::new(1);
    let output = harness
        .command()
        .args([
            "exec",
            "--",
            env!("CARGO_BIN_EXE_fixture-backend"),
            "exit",
            "0",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(lease_files(&harness.paths), Vec::<String>::new());
}

#[test]
fn a_running_request_keeps_its_lease_and_a_starting_coordinator_removes_only_dead_ones() {
    let mut harness = Harness::seeded(1, None, |state| {
        let leases = state.join("leases");
        fs::create_dir(&leases).unwrap();
        fs::write(leases.join("1-dead"), "").unwrap();
        fs::write(leases.join("2-dead"), "").unwrap();
    });
    assert_eq!(lease_files(&harness.paths), Vec::<String>::new());
    let held = harness.spawn_hold("held");
    let mut running = Harness::accepted(&held);
    assert_eq!(lease_files(&harness.paths).len(), 1);
    running.write_all(b"F").unwrap();
    for child in &mut harness.children {
        assert!(child.wait().unwrap().success());
    }
    assert_eq!(lease_files(&harness.paths), Vec::<String>::new());
}

struct KillOnDrop(std::process::Child);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_coordinator_log_above_its_limit_moves_aside_while_it_runs() {
    let root = common::scratch("bqe-");
    let sockets = common::sockets();
    let state = root.path().join("state");
    fs::create_dir(&state).unwrap();
    let paths = Paths {
        root: state.clone(),
        config: state.join("config.toml"),
        database: state.join("queue.sqlite3"),
        socket: sockets.path().join("control.sock"),
    };
    Config {
        backend: PathBuf::from(env!("CARGO_BIN_EXE_fixture-backend")),
        log_limit_bytes: 64,
        ..Config::default()
    }
    .save(&paths)
    .unwrap();
    let log = state.join("daemon.log");
    fs::write(&log, [b'x'; 1024]).unwrap();
    let mut daemon = KillOnDrop(
        Command::new(env!("CARGO_BIN_EXE_bazelqueue"))
            .args(["daemon", "run"])
            .env("BAZELQUEUE_HOME", &state)
            .env("BAZELQUEUE_SOCKET", &paths.socket)
            .env("HOME", root.path())
            .stdout(Stdio::null())
            .stderr(fs::OpenOptions::new().append(true).open(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    let backup = state.join("daemon.log.1");
    until(|| backup.exists());
    assert_eq!(fs::metadata(&backup).unwrap().len(), 1024);
    until(|| fs::metadata(&log).is_ok_and(|log| log.len() < 1024));
    assert!(daemon.0.try_wait().unwrap().is_none());
}

#[test]
fn a_failed_backend_is_terminal_and_visible_in_status() {
    let harness = Harness::new(1);
    let output = harness
        .command()
        .args([
            "exec",
            "--",
            env!("CARGO_BIN_EXE_fixture-backend"),
            "exit",
            "36",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(36));
    let output = harness.command().arg("status").output().unwrap();
    let status = String::from_utf8(output.stdout).unwrap();
    assert!(status.contains("failed exec exit=36"), "{status}");
    assert!(status.contains("backend exited with code 36"), "{status}");
    let store = bazelqueue::store::Store::open(&harness.paths).unwrap();
    let mut job = store
        .jobs()
        .unwrap()
        .into_iter()
        .find(|job| job.code == Some(36))
        .unwrap();
    assert!(
        bazelqueue::summary::load(&harness.paths, &job.request.id)
            .unwrap()
            .unwrap()
            .reason
            .is_none()
    );
    job.reason = Some("disk full writing completion receipt".into());
    store.save(&job).unwrap();
    let waited = harness
        .command()
        .args(["wait", &job.request.id])
        .output()
        .unwrap();
    assert_eq!(waited.status.code(), Some(36));
    assert!(
        String::from_utf8(waited.stdout)
            .unwrap()
            .contains("disk full writing completion receipt")
    );
}

#[test]
fn stdout_stdin_and_non_utf8_arguments_are_preserved() {
    let harness = Harness::new(1);
    let argument = OsString::from_vec(vec![0xff, b' ', b'\"', 0xfe]);
    let output = harness
        .command()
        .args([
            "exec",
            "--",
            env!("CARGO_BIN_EXE_fixture-backend"),
            "argv",
            "",
        ])
        .arg(&argument)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let args: Vec<Vec<u8>> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(args, vec![vec![], vec![0xff, b' ', b'\"', 0xfe]]);
    let mut child = harness
        .command()
        .args(["exec", "--", env!("CARGO_BIN_EXE_fixture-backend"), "echo"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"exact\0stdin\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"exact\0stdin\n");
    let result = harness
        .command()
        .args([
            "exec",
            "--",
            env!("CARGO_BIN_EXE_fixture-backend"),
            "exit",
            "9",
        ])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(9));
}

#[test]
fn status_json_tells_each_queued_job_its_position_reason_and_entry_time() {
    let mut harness = Harness::new(1);
    let first = harness.spawn_hold("first");
    let mut running = Harness::accepted(&first);
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let second = harness.spawn_hold("second");
    harness.wait(|s| s.jobs.iter().filter(|job| job.state == "queued").count() == 1);
    let third = harness.spawn_hold("third");
    harness.wait(|s| {
        s.jobs
            .iter()
            .filter(|job| job.state == "queued")
            .all(|job| job.wait.is_some())
            && s.jobs.iter().filter(|job| job.state == "queued").count() == 2
    });
    let output = harness
        .command()
        .args(["status", "--json"])
        .output()
        .unwrap();
    let status: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let jobs = status["jobs"].as_array().unwrap();
    let running_job = jobs.iter().find(|job| job["state"] == "running").unwrap();
    assert!(running_job.get("wait").is_none());
    let queued: Vec<_> = jobs.iter().filter(|job| job["state"] == "queued").collect();
    assert_eq!(queued.len(), 2);
    for (index, job) in queued.iter().enumerate() {
        assert_eq!(job["wait"]["position"], index + 1);
        assert_eq!(job["wait"]["kind"], "waiting_for_memory");
        assert_eq!(
            job["wait"]["reason"],
            "needs 1536 MiB of free memory to start"
        );
        assert!(job["queued_at_ms"].as_u64().unwrap() >= before);
    }
    assert!(queued[0]["queued_at_ms"].as_u64() <= queued[1]["queued_at_ms"].as_u64());
    for field in ["sequence", "request", "state", "cancel"] {
        assert!(queued[0].get(field).is_some(), "{field} must stay");
    }
    running.write_all(b"F").unwrap();
    let mut next = Harness::accepted(&second);
    next.write_all(b"F").unwrap();
    let mut last = Harness::accepted(&third);
    last.write_all(b"F").unwrap();
}

#[test]
fn a_busy_mac_starts_nothing_beside_a_build_until_it_calms_down() {
    let mut harness = Harness::new(2);
    let sensor = harness.paths.root.join("resources.json");
    let write = |load: f64| {
        let sample = serde_json::json!({"pressure":2,"total_mib":18432,"available_mib":12000,"swap_in_bytes":0,"swap_out_bytes":0,"swap_used_mib":0,"disk_free_mib":1048576,"load_per_cpu":load,"cpu_busy_percent":100.0});
        platform::atomic_write(&sensor, &serde_json::to_vec(&sample).unwrap()).unwrap()
    };
    let limit = |s: &Snapshot| s.resources.as_ref().and_then(|r| r.limit);
    write(7.8);
    harness.wait(|s| limit(s) == Some(Limit::Busy));
    let first = harness.spawn_hold("first");
    let mut running = Harness::accepted(&first);
    let second = harness.spawn_hold("second");
    let waiting = harness.wait(|s| {
        s.jobs.iter().any(|job| {
            job.state == "queued"
                && job
                    .wait
                    .as_ref()
                    .is_some_and(|wait| wait.reason == Limit::Busy.reason())
        })
    });
    let started = waiting.jobs.iter().find(|job| job.state == "running");
    assert_eq!(started.unwrap().request.budget.cpu, 2);
    assert!(second.accept().is_err());
    write(2.0);
    let mut parallel = Harness::accepted(&second);
    running.write_all(b"F").unwrap();
    parallel.write_all(b"F").unwrap();
}

#[test]
fn warning_alone_lets_builds_run_side_by_side() {
    let mut harness = Harness::new(2);
    fs::write(harness.paths.root.join("pressure"), "2").unwrap();
    harness.wait(|s| s.pressure == "warning" && !s.held);
    let first = harness.spawn_hold("first");
    let second = harness.spawn_hold("second");
    let mut running = Harness::accepted(&first);
    let mut parallel = Harness::accepted(&second);
    running.write_all(b"F").unwrap();
    parallel.write_all(b"F").unwrap();
}

#[test]
fn critical_pressure_starts_nothing_beside_a_build_until_it_ends() {
    let mut harness = Harness::new(2);
    let limit = |s: &Snapshot| s.resources.as_ref().and_then(|r| r.limit);
    fs::write(harness.paths.root.join("pressure"), "4").unwrap();
    harness.wait(|s| limit(s) == Some(Limit::PressureCritical));
    let first = harness.spawn_hold("first");
    let mut running = Harness::accepted(&first);
    let second = harness.spawn_hold("second");
    let before = harness.wait(|s| s.jobs.iter().any(|job| job.state == "queued"));
    let granted = before
        .jobs
        .iter()
        .find(|job| job.state == "running")
        .unwrap()
        .request
        .budget
        .clone();
    assert_eq!((granted.cpu, granted.memory_mib), (8, 1536));
    assert!(second.accept().is_err());
    fs::write(harness.paths.root.join("pressure"), "1").unwrap();
    let mut parallel = Harness::accepted(&second);
    let after = harness.wait(|s| s.jobs.iter().filter(|job| job.state == "running").count() == 2);
    assert_eq!(limit(&after), None);
    assert!(
        after
            .jobs
            .iter()
            .any(|job| job.state == "running" && job.request.budget == granted)
    );
    running.write_all(b"F").unwrap();
    parallel.write_all(b"F").unwrap();
}

#[test]
fn low_disk_holds_a_build_until_space_returns() {
    let mut harness = Harness::new(1);
    let sensor = harness.paths.root.join("resources.json");
    let sample = |free: u64| serde_json::json!({"pressure":1,"total_mib":18432,"available_mib":12000,"swap_in_bytes":0,"swap_out_bytes":0,"swap_used_mib":0,"disk_free_mib":free});
    platform::atomic_write(&sensor, &serde_json::to_vec(&sample(1024)).unwrap()).unwrap();
    harness.wait(|s| s.resources.as_ref().and_then(|r| r.limit) == Some(Limit::DiskCritical));
    let listener = harness.spawn_hold("waits");
    harness.wait(|s| s.jobs.iter().any(|job| job.state == "queued"));
    assert!(listener.accept().is_err());
    platform::atomic_write(&sensor, &serde_json::to_vec(&sample(1_048_576)).unwrap()).unwrap();
    let mut running = Harness::accepted(&listener);
    running.write_all(b"F").unwrap();
}

#[test]
fn low_disk_lets_one_build_start_and_keeps_the_next_waiting() {
    let mut harness = Harness::new(2);
    let sensor = harness.paths.root.join("resources.json");
    let sample = |free: u64| serde_json::json!({"pressure":2,"total_mib":18432,"available_mib":12000,"swap_in_bytes":0,"swap_out_bytes":0,"swap_used_mib":10210,"disk_free_mib":free});
    platform::atomic_write(&sensor, &serde_json::to_vec(&sample(9060)).unwrap()).unwrap();
    harness.wait(|s| s.resources.as_ref().and_then(|r| r.limit) == Some(Limit::DiskLow) && !s.held);
    let first = harness.spawn_hold("first");
    let mut running = Harness::accepted(&first);
    let waits = harness.spawn_hold("waits");
    harness.wait(|s| s.jobs.iter().any(|job| job.state == "queued"));
    assert!(waits.accept().is_err());
    platform::atomic_write(&sensor, &serde_json::to_vec(&sample(1_048_576)).unwrap()).unwrap();
    let mut parallel = Harness::accepted(&waits);
    running.write_all(b"F").unwrap();
    parallel.write_all(b"F").unwrap();
}

#[test]
fn a_build_waits_until_free_and_compressible_memory_hold_a_bazel_server() {
    let mut harness = Harness::new(2);
    let sensor = harness.paths.root.join("resources.json");
    let write = |available: u64, compressible: u64| {
        let sample = serde_json::json!({"pressure":1,"total_mib":18432,"available_mib":available,"compressible_mib":compressible,"swap_disk_free_mib":1048576,"swap_in_bytes":0,"swap_out_bytes":0,"swap_used_mib":0,"disk_free_mib":1048576});
        platform::atomic_write(&sensor, &serde_json::to_vec(&sample).unwrap()).unwrap()
    };
    write(32768, 0);
    let busy = emulated_workspace(&harness, "busy");
    emulated_workspace(&harness, "next");
    let holder = UnixListener::bind(harness.sockets.path().join("busy.sock")).unwrap();
    fs::write(
        busy.join("hold"),
        holder
            .local_addr()
            .unwrap()
            .as_pathname()
            .unwrap()
            .as_os_str()
            .as_encoded_bytes(),
    )
    .unwrap();
    let child = emulated_bazel(&harness, "busy", &["build", "//:x"])
        .spawn()
        .unwrap();
    harness.children.push(child);
    let mut running = Harness::accepted(&holder);
    let reserved = harness
        .wait(|s| s.jobs.iter().any(|job| job.state == "running"))
        .jobs
        .iter()
        .find(|job| job.state == "running")
        .unwrap()
        .request
        .budget
        .memory_mib;
    let mut config = Config::load(&harness.paths).unwrap();
    config.cpu_capacity = 16;
    config.memory_capacity_mib = 16384;
    config.save(&harness.paths).unwrap();
    // Margin of 1024 MiB, then about 500 MiB beyond what the running build was promised.
    write(reserved + 1024 + 500, 0);
    let child = emulated_bazel(&harness, "next", &["build", "//:x"])
        .spawn()
        .unwrap();
    harness.children.push(child);
    harness.wait(|s| {
        s.jobs
            .iter()
            .any(|job| job.state == "queued" && job.request.budget.memory_mib == 1536)
    });
    write(reserved + 1024 + 500, 2000);
    harness.wait(|s| {
        s.jobs
            .iter()
            .any(|job| job.state == "finished" && job.code == Some(0))
    });
    running.write_all(b"F").unwrap();
}

#[test]
fn memory_of_a_server_bazel_replaced_is_not_promised_a_second_time() {
    let mut harness = Harness::new(2);
    let (mut recorded, state) = stalling_server(&mut harness, "busy");
    emulated_workspace(&harness, "next");
    let (_client, mut running) = held_build(&mut harness, "busy", &state);
    recorded.0.kill().unwrap();
    recorded.0.wait().unwrap();
    // Short of both servers by less than the 128 MiB the new server already holds.
    let sample = serde_json::json!({"pressure":1,"total_mib":18432,"available_mib":1024 + 2 * 1536 - 100,"swap_in_bytes":0,"swap_out_bytes":0,"swap_used_mib":0,"disk_free_mib":1048576});
    platform::atomic_write(
        &harness.paths.root.join("resources.json"),
        &serde_json::to_vec(&sample).unwrap(),
    )
    .unwrap();
    let next = emulated_bazel(&harness, "next", &["build", "//:x"])
        .spawn()
        .unwrap();
    harness.children.push(next);
    harness.wait(|s| {
        s.jobs.iter().any(|job| {
            job.state == "queued"
                && job.wait.as_ref().is_some_and(|wait| {
                    wait.kind == bazelqueue::protocol::WaitKind::WaitingForMemory
                })
        })
    });

    let socket = harness.sockets.path().join("server.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let base = state.join("output_base");
    let replacement = FakeServer(
        Command::new(env!("CARGO_BIN_EXE_fixture-backend"))
            .arg("memory-hold")
            .arg(&socket)
            .arg(format!(
                "--workspace_directory={}",
                harness
                    .root
                    .path()
                    .join("busy")
                    .canonicalize()
                    .unwrap()
                    .display()
            ))
            .arg(format!("--output_base={}", base.display()))
            .spawn()
            .unwrap(),
    );
    let _held = Harness::accepted(&listener);
    fs::create_dir_all(base.join("server")).unwrap();
    fs::write(
        base.join("server/server.pid.txt"),
        replacement.0.id().to_string(),
    )
    .unwrap();
    harness.wait(|s| {
        s.jobs
            .iter()
            .any(|job| job.state == "finished" && job.code == Some(0))
    });
    running.write_all(b"F").unwrap();
}

#[test]
fn a_build_whose_usual_peak_is_not_free_starts_once_its_server_fits() {
    let mut harness = Harness::new(2);
    let sensor = harness.paths.root.join("resources.json");
    let write = |available: u64| {
        let sample = serde_json::json!({"pressure":1,"total_mib":18432,"available_mib":available,"swap_in_bytes":0,"swap_out_bytes":0,"swap_used_mib":0,"disk_free_mib":1048576});
        platform::atomic_write(&sensor, &serde_json::to_vec(&sample).unwrap()).unwrap()
    };
    write(32768);
    let busy = emulated_workspace(&harness, "busy");
    emulated_workspace(&harness, "next");
    let holder = UnixListener::bind(harness.sockets.path().join("busy.sock")).unwrap();
    fs::write(
        busy.join("hold"),
        holder
            .local_addr()
            .unwrap()
            .as_pathname()
            .unwrap()
            .as_os_str()
            .as_encoded_bytes(),
    )
    .unwrap();
    let child = emulated_bazel(&harness, "busy", &["build", "//:x"])
        .spawn()
        .unwrap();
    harness.children.push(child);
    let mut running = Harness::accepted(&holder);
    let reserved = harness
        .wait(|s| s.jobs.iter().any(|job| job.state == "running"))
        .jobs
        .iter()
        .find(|job| job.state == "running")
        .unwrap()
        .request
        .budget
        .memory_mib;
    let mut config = Config::load(&harness.paths).unwrap();
    config.cpu_capacity = 16;
    config.memory_capacity_mib = 16384;
    config.save(&harness.paths).unwrap();
    let key = estimate_key(&harness, "next");
    bazelqueue::estimate::record(&harness.paths.root, &key, 9000).unwrap();
    // Margin of 1024 MiB, then a Bazel server beyond what the running build was promised.
    write(reserved + 1024 + 1536);
    let child = emulated_bazel(&harness, "next", &["build", "//:x"])
        .spawn()
        .unwrap();
    harness.children.push(child);
    let finished = harness.wait(|s| {
        s.jobs
            .iter()
            .any(|job| job.state == "finished" && job.code == Some(0))
    });
    let next = finished
        .jobs
        .iter()
        .find(|job| job.state == "finished" && job.code == Some(0))
        .unwrap();
    let budget = &next.request.budget;
    assert_eq!(budget.estimate.unwrap().memory_mib, 11_250);
    assert_eq!(budget.memory_mib, 1536);
    running.write_all(b"F").unwrap();
}

#[test]
fn a_finished_build_leaves_its_measured_memory_for_its_output_base() {
    let mut harness = Harness::new(1);
    fs::write(
        harness.paths.root.join("resources.json"),
        r#"{"pressure":1,"total_mib":65536,"available_mib":32768,"swap_in_bytes":0,"swap_out_bytes":0,"swap_used_mib":0,"disk_free_mib":1048576}"#,
    )
    .unwrap();
    let state = emulated_workspace(&harness, "measured");
    let holder = UnixListener::bind(harness.sockets.path().join("measured.sock")).unwrap();
    fs::write(
        state.join("hold"),
        holder
            .local_addr()
            .unwrap()
            .as_pathname()
            .unwrap()
            .as_os_str()
            .as_encoded_bytes(),
    )
    .unwrap();
    let child = emulated_bazel(&harness, "measured", &["build", "//:x"])
        .spawn()
        .unwrap();
    harness.children.push(child);
    let mut running = Harness::accepted(&holder);
    let at_ms = |s: &Snapshot| s.resources.as_ref().map_or(0, |r| r.sample.at_ms);
    let started = harness.wait(|s| s.jobs.iter().any(|job| job.state == "running"));
    let lane = started
        .jobs
        .iter()
        .find(|job| job.state == "running")
        .unwrap()
        .request
        .lane
        .clone();
    let sampled = at_ms(&started) + 1500;
    harness.wait(|s| at_ms(s) >= sampled);
    running.write_all(b"F").unwrap();
    let finished = harness.wait(|s| s.jobs.iter().any(|job| job.state == "finished"));
    let recorded = at_ms(&finished) + 1500;
    harness.wait(|s| at_ms(s) >= recorded);
    let store = bazelqueue::store::Store::open(&harness.paths).unwrap();
    assert!(store.lane_memory().unwrap().needed_mib(&lane).is_some());
}

#[test]
fn queued_cancellation_never_executes_the_target() {
    let mut harness = Harness::new(1);
    let first = harness.spawn_hold("first");
    let mut running = Harness::accepted(&first);
    let next = harness.spawn_hold("next");
    let snapshot = harness.wait(|s| s.jobs.iter().any(|job| job.state == "queued"));
    let id = snapshot
        .jobs
        .iter()
        .find(|job| job.state == "queued")
        .unwrap()
        .request
        .id
        .clone();
    let output = harness.command().args(["cancel", &id]).output().unwrap();
    assert!(output.status.success());
    harness.wait(|s| {
        s.jobs
            .iter()
            .any(|job| job.request.id == id && job.terminal())
    });
    assert!(next.accept().is_err());
    running.write_all(b"F").unwrap();
}

#[test]
fn lowering_limits_preserves_active_budget_and_reprofiles_waiters() {
    let mut harness = Harness::new(1);
    let first = harness.spawn_hold("first");
    let mut running = Harness::accepted(&first);
    let next = harness.spawn_hold("next");
    harness.wait(|s| s.jobs.iter().any(|job| job.state == "queued"));
    let mut config = Config::load(&harness.paths).unwrap();
    config.cpu_capacity = 4;
    config.memory_capacity_mib = 2048;
    config.action_memory_mib = Some(1024);
    config.save(&harness.paths).unwrap();
    let snapshot = harness.wait(|s| {
        s.cpu_capacity == 4
            && s.jobs
                .iter()
                .any(|job| job.state == "queued" && job.request.budget.cpu == 4)
    });
    assert_eq!(
        snapshot
            .jobs
            .iter()
            .find(|job| job.state == "running")
            .unwrap()
            .request
            .budget
            .cpu,
        8
    );
    harness.daemon.kill().unwrap();
    harness.daemon.wait().unwrap();
    harness.wait(|s| s.jobs.iter().any(|job| job.state == "running"));
    running.write_all(b"F").unwrap();
    let mut admitted = Harness::accepted(&next);
    admitted.write_all(b"F").unwrap();
}

#[test]
#[ignore = "requires BAZELQUEUE_TEST_BAZEL; real Bazel run-phase restart"]
fn native_run_target_reconnects_and_accepts_cancel_after_restart() {
    let mut harness = Harness::new(1);
    let socket = harness.sockets.path().join("target.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    native_workspace(
        &harness,
        &format!(
            r#"genrule(name="runner",outs=["runner.sh"],executable=True,cmd="echo '#!/bin/sh' > $@; echo 'exec {} hold {}' >> $@; chmod +x $@")"#,
            env!("CARGO_BIN_EXE_fixture-backend"),
            socket.display()
        ),
    );
    let mut args = native_args(&harness, "run");
    args.push("//:runner".into());
    let child = native_command(&harness, args)
        .stdout(Stdio::null())
        .stderr(Stdio::from(
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(harness.root.path().join("native-output.log"))
                .unwrap(),
        ))
        .spawn()
        .unwrap();
    harness.children.push(child);
    let _target = Harness::accepted(&listener);
    let snapshot = harness.wait(|s| s.jobs.iter().any(|job| job.state == "run_phase"));
    let id = snapshot.jobs[0].request.id.clone();
    harness.daemon.kill().unwrap();
    harness.daemon.wait().unwrap();
    harness.wait(|s| s.jobs.iter().any(|job| job.state == "run_phase"));
    let output = harness.command().args(["cancel", &id]).output().unwrap();
    assert!(output.status.success());
    harness.wait(|s| {
        s.jobs
            .iter()
            .any(|job| job.request.id == id && job.terminal())
    });
    assert!(!harness.children[0].wait().unwrap().success());
}

#[test]
fn setup_is_reversible_and_does_not_overwrite_foreign_files_implicitly() {
    let harness = Harness::new(1);
    let bin = harness.root.path().join("bin");
    fs::create_dir(&bin).unwrap();
    fs::write(bin.join("bazelisk"), "original").unwrap();
    let status = harness
        .command()
        .args([
            "setup",
            "--backend",
            env!("CARGO_BIN_EXE_fixture-backend"),
            "--bin-dir",
        ])
        .arg(&bin)
        .output()
        .unwrap();
    assert!(!status.status.success());
    assert_eq!(fs::read(bin.join("bazelisk")).unwrap(), b"original");
    let output = harness
        .command()
        .args([
            "setup",
            "--replace",
            "--backend",
            env!("CARGO_BIN_EXE_fixture-backend"),
            "--bin-dir",
        ])
        .arg(&bin)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = harness.command().arg("uninstall").output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(bin.join("bazelisk")).unwrap(), b"original");
    assert!(!bin.join("bazel").exists());
}

fn upgrade_setup(harness: &Harness) -> std::process::Output {
    let bin = harness.root.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    harness
        .command()
        .args([
            "setup",
            "--backend",
            env!("CARGO_BIN_EXE_fixture-backend"),
            "--bin-dir",
        ])
        .arg(&bin)
        .env("SHELL", "/bin/zsh")
        .env_remove("ZDOTDIR")
        .output()
        .unwrap()
}

fn assert_upgraded(mut harness: Harness, previous: Snapshot) {
    let output = upgrade_setup(&harness);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains(&format!("replaced coordinator {}", previous.daemon.pid)),
        "{stdout}"
    );
    assert!(harness.daemon.wait().unwrap().success());
    let current = harness.snapshot().expect("no coordinator after upgrade");
    assert_ne!(current.daemon, previous.daemon);
    assert_eq!(current.version, coordinator::VERSION);
    assert_eq!(
        current.executable.unwrap(),
        harness.paths.root.join("current").canonicalize().unwrap()
    );
    assert!(!current.drained);
    let status = harness.command().arg("status").output().unwrap();
    let text = String::from_utf8_lossy(&status.stdout);
    assert!(
        text.contains(&format!("bazelqueue {} |", coordinator::VERSION)),
        "{text}"
    );
    assert!(!text.contains("warning"), "{text}");
    let build = harness.spawn_hold("after-upgrade");
    let mut admitted = Harness::accepted(&build);
    admitted.write_all(b"F").unwrap();
    assert!(harness.children[0].wait().unwrap().success());
}

fn configure(harness: &Harness, memory_capacity_mib: u64, action_memory_mib: u64) {
    fs::write(
        &harness.paths.config,
        format!(
            "backend = {:?}\nmemory_capacity_mib = {memory_capacity_mib}\naction_memory_mib = {action_memory_mib}\n",
            env!("CARGO_BIN_EXE_fixture-backend")
        ),
    )
    .unwrap();
}

#[test]
fn action_memory_written_by_setup_follows_a_lowered_memory_capacity() {
    let harness = Harness::new(1);
    let written_by_setup = (Config::default().memory_capacity_mib * 2 / 3).max(256);
    for lowered in [written_by_setup - 1, written_by_setup / 2] {
        configure(&harness, lowered, written_by_setup);
        let show = harness.command().args(["config", "show"]).output().unwrap();
        let text = String::from_utf8_lossy(&show.stdout);
        assert!(show.status.success(), "{show:?}");
        assert!(
            text.contains(&format!(
                "# action_memory_mib = {} follows memory_capacity_mib",
                lowered * 2 / 3
            )),
            "{text}"
        );
    }
}

fn assert_action_memory_advice(harness: &Harness, command: &[&str]) {
    let output = harness.command().args(command).output().unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{command:?}");
    assert!(
        error.contains(&format!(
            "action_memory_mib = 5000 does not fit memory_capacity_mib = 4096: set action_memory_mib to at most 4096, or to 2730 (two thirds, the default), or delete the line so it follows memory_capacity_mib in {}",
            harness.paths.config.display()
        )),
        "{command:?}: {error}"
    );
}

#[test]
fn an_action_memory_set_by_hand_that_no_longer_fits_says_what_to_set_and_where() {
    let harness = Harness::new(1);
    configure(&harness, 4096, 5000);
    assert_action_memory_advice(&harness, &["config", "show"]);
}

#[test]
fn doctor_warns_of_an_action_memory_that_no_longer_fits_before_a_build_fails() {
    let harness = Harness::new(1);
    configure(&harness, 4096, 5000);
    assert_action_memory_advice(&harness, &["doctor"]);
}

#[test]
fn upgrade_replaces_a_coordinator_that_rejects_the_new_configuration() {
    let harness = Harness::with_coordinator(1, Some("unversioned"));
    let previous = harness.snapshot().unwrap();
    assert_eq!(previous.version, "");
    let status = harness.command().arg("status").output().unwrap();
    let text = String::from_utf8_lossy(&status.stdout);
    assert!(text.contains("bazelqueue unreported (older) |"), "{text}");
    assert!(
        text.contains(&format!(
            "warning: coordinator {} runs bazelqueue unreported (older), but this bazelqueue is {}; run `bazelqueue setup`",
            previous.daemon.pid,
            coordinator::VERSION
        )),
        "{text}"
    );
    let doctor = harness.command().arg("doctor").output().unwrap();
    assert!(!doctor.status.success());
    assert!(
        String::from_utf8_lossy(&doctor.stderr).contains("run `bazelqueue setup`"),
        "{doctor:?}"
    );
    assert_upgraded(harness, previous);
}

#[test]
fn upgrade_retires_a_coordinator_of_another_version() {
    let harness = Harness::with_coordinator(1, Some("0.0.1"));
    let previous = harness.snapshot().unwrap();
    assert_eq!(previous.version, "0.0.1");
    assert_upgraded(harness, previous);
}

fn queued(snapshot: &Snapshot) -> usize {
    snapshot
        .jobs
        .iter()
        .filter(|job| job.state == "queued")
        .count()
}

fn assert_not_started(listener: &UnixListener) {
    assert!(matches!(
        listener.accept(),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
    ));
}

#[test]
fn upgrade_hands_running_and_queued_jobs_of_released_guardians_to_the_installed_coordinator() {
    let mut harness = Harness::with_coordinator(1, Some("0.0.1"));
    let previous = harness.snapshot().unwrap();
    let first = harness.spawn_hold_as("running", Some("0.0.1"));
    let mut running = Harness::accepted(&first);
    let second = harness.spawn_hold_as("second", Some("0.0.1"));
    harness.wait(|s| queued(s) == 1);
    let third = harness.spawn_hold_as("third", Some("0.0.1"));
    let before = harness.wait(|s| queued(s) == 2);
    let output = upgrade_setup(&harness);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains(&format!("replaced coordinator {}", previous.daemon.pid)),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(harness.daemon.wait().unwrap().success());
    let installed = harness.paths.root.join("current").canonicalize().unwrap();
    let current = harness.wait(|s| {
        s.jobs
            .iter()
            .filter(|job| !job.terminal())
            .all(|job| job.child.is_some() || job.state == "queued")
    });
    assert_eq!(current.version, coordinator::VERSION);
    assert_eq!(current.executable.as_deref(), Some(installed.as_path()));
    assert!(!current.drained);
    let states = |snapshot: &Snapshot| {
        snapshot
            .jobs
            .iter()
            .map(|job| (job.request.id.clone(), job.state.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(states(&current), states(&before));
    let stable = |harness: &Harness| {
        for _ in 0..20 {
            let snapshot = harness.snapshot().expect("coordinator disappeared");
            assert_eq!(
                snapshot.daemon, current.daemon,
                "another coordinator took over"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    stable(&harness);
    assert_not_started(&first);
    assert_not_started(&second);
    running.write_all(b"F").unwrap();
    let mut next = Harness::accepted(&second);
    assert_not_started(&third);
    next.write_all(b"F").unwrap();
    let mut last = Harness::accepted(&third);
    last.write_all(b"F").unwrap();
    for child in &mut harness.children {
        assert!(child.wait().unwrap().success());
    }
    stable(&harness);
    let finished = harness.snapshot().unwrap();
    assert_eq!(
        finished
            .jobs
            .iter()
            .filter(|job| job.state == "finished" && job.code == Some(0))
            .count(),
        3
    );
}

#[test]
fn a_guardian_relaunches_the_installed_coordinator_instead_of_its_own_image() {
    let mut harness = Harness::new(1);
    let installed = harness.paths.root.join("installed");
    fs::write(
        &installed,
        format!(
            "#!/bin/sh\nBAZELQUEUE_FIXTURE_COORDINATOR=9.9.9-installed exec '{}' \"$@\"\n",
            env!("CARGO_BIN_EXE_bazelqueue")
        ),
    )
    .unwrap();
    fs::set_permissions(
        &installed,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    std::os::unix::fs::symlink(&installed, harness.paths.root.join("current")).unwrap();
    let first = harness.spawn_hold("a");
    let mut running = Harness::accepted(&first);
    let second = harness.spawn_hold("b");
    harness.wait(|s| queued(s) == 1);
    harness.daemon.kill().unwrap();
    harness.daemon.wait().unwrap();
    let relaunched = harness.wait(|s| s.version == "9.9.9-installed");
    assert_eq!(
        relaunched
            .jobs
            .iter()
            .map(|job| job.state.as_str())
            .collect::<Vec<_>>(),
        ["running", "queued"]
    );
    running.write_all(b"F").unwrap();
    let mut next = Harness::accepted(&second);
    next.write_all(b"F").unwrap();
    for child in &mut harness.children {
        assert!(child.wait().unwrap().success());
    }
}

#[test]
fn setup_keeps_a_current_coordinator() {
    let mut harness = Harness::new(1);
    let previous = harness.snapshot().unwrap();
    assert_eq!(previous.version, coordinator::VERSION);
    let output = upgrade_setup(&harness);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("replaced coordinator"));
    assert!(harness.daemon.try_wait().unwrap().is_none());
    assert_eq!(harness.snapshot().unwrap().daemon, previous.daemon);
}

/// A workspace whose `bazel` is the fixture standing in for Bazel 8.4.2.
fn emulated_workspace(harness: &Harness, name: &str) -> PathBuf {
    let workspace = harness.root.path().join(name);
    let state = harness.root.path().join(format!("{name}-bazel"));
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&state).unwrap();
    fs::write(workspace.join("MODULE.bazel"), "").unwrap();
    fs::write(workspace.join(".bazelversion"), "8.4.2\n").unwrap();
    fs::write(state.join("server_pid"), std::process::id().to_string()).unwrap();
    state
}
fn emulated_bazel(harness: &Harness, name: &str, args: &[&str]) -> Command {
    let shim = harness.root.path().join("bazel");
    if !shim.exists() {
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_bazelqueue"), &shim).unwrap();
    }
    let mut command = Command::new(shim);
    command
        .args(args)
        .env("BAZELQUEUE_HOME", &harness.paths.root)
        .env("BAZELQUEUE_SOCKET", &harness.paths.socket)
        .env("HOME", harness.root.path())
        .env(
            "BAZELQUEUE_FIXTURE_BAZEL",
            harness.root.path().join(format!("{name}-bazel")),
        )
        .current_dir(harness.root.path().join(name))
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command
}
fn emulated_log(state: &std::path::Path) -> Vec<String> {
    fs::read_to_string(state.join("log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}
fn finished_ok(command: &mut Command) -> String {
    let output = command.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "{stderr}");
    stderr
}

#[test]
fn a_server_slower_than_15_seconds_to_answer_keeps_its_job_managed() {
    let harness = Harness::new(1);
    fs::write(
        harness.paths.root.join("resources.json"),
        r#"{"pressure":1,"total_mib":65536,"available_mib":32768,"swap_in_bytes":0,"swap_out_bytes":0,"swap_used_mib":0,"disk_free_mib":1048576}"#,
    )
    .unwrap();
    let cold = emulated_workspace(&harness, "cold");
    fs::write(cold.join("info_delay_ms"), "16000").unwrap();
    finished_ok(&mut emulated_bazel(&harness, "cold", &["build", "//:x"]));
    let snapshot = harness.snapshot().unwrap();
    assert_eq!(snapshot.jobs[0].server.as_ref().unwrap().version, "8.4.2");
}

#[test]
fn each_worktree_output_base_is_its_own_lane() {
    let mut harness = Harness::new(3);
    let sensor = harness.paths.root.join("resources.json");
    let sample = |free: u64| {
        format!(
            r#"{{"pressure":1,"total_mib":65536,"available_mib":32768,"swap_in_bytes":0,"swap_out_bytes":0,"swap_used_mib":0,"disk_free_mib":{free}}}"#
        )
    };
    fs::write(&sensor, sample(1024)).unwrap();
    harness.wait(|s| s.resources.as_ref().and_then(|r| r.limit) == Some(Limit::DiskCritical));
    let mut holders = Vec::new();
    for name in ["one", "two"] {
        let state = emulated_workspace(&harness, name);
        let holder =
            UnixListener::bind(harness.sockets.path().join(format!("{name}.sock"))).unwrap();
        holder.set_nonblocking(true).unwrap();
        fs::write(
            state.join("hold"),
            holder
                .local_addr()
                .unwrap()
                .as_pathname()
                .unwrap()
                .as_os_str()
                .as_encoded_bytes(),
        )
        .unwrap();
        let child = emulated_bazel(&harness, name, &["build", "//:x"])
            .spawn()
            .unwrap();
        harness.children.push(child);
        holders.push(holder);
    }
    harness.wait(|s| s.jobs.iter().filter(|job| job.state == "queued").count() == 2);
    fs::write(&sensor, sample(1_048_576)).unwrap();
    let mut running: Vec<_> = holders.iter().map(Harness::accepted).collect();
    let snapshot = harness.snapshot().unwrap();
    let mut lanes: Vec<_> = snapshot
        .jobs
        .iter()
        .filter(|job| job.state == "running")
        .filter_map(|job| job.server.as_ref().map(|server| server.output_base.clone()))
        .collect();
    lanes.sort();
    lanes.dedup();
    assert_eq!(lanes.len(), 2, "two worktrees, two lanes, both running");
    for stream in &mut running {
        stream.write_all(b"F").unwrap();
    }
}

#[test]
fn an_up_to_date_build_starts_at_once_while_the_queue_is_full() {
    let mut harness = Harness::new(1);
    fs::write(
        harness.paths.root.join("resources.json"),
        r#"{"pressure":1,"total_mib":65536,"available_mib":9000,"swap_in_bytes":0,"swap_out_bytes":0,"swap_used_mib":0,"disk_free_mib":1048576}"#,
    )
    .unwrap();
    let busy = emulated_workspace(&harness, "busy");
    let fresh = emulated_workspace(&harness, "fresh");
    fs::write(fresh.join("check"), "0").unwrap();

    let first = finished_ok(&mut emulated_bazel(&harness, "fresh", &["build", "//:x"]));
    assert_eq!(
        emulated_log(&fresh),
        ["run"],
        "no check before Bazel built here"
    );
    assert!(!first.contains("at once"));

    let holder = UnixListener::bind(harness.sockets.path().join("busy.sock")).unwrap();
    fs::write(
        busy.join("hold"),
        holder
            .local_addr()
            .unwrap()
            .as_pathname()
            .unwrap()
            .as_os_str()
            .as_encoded_bytes(),
    )
    .unwrap();
    let child = emulated_bazel(&harness, "busy", &["build", "//:x"])
        .spawn()
        .unwrap();
    harness.children.push(child);
    let mut running = Harness::accepted(&holder);

    let fast = emulated_bazel(&harness, "fresh", &["build", "//:x"])
        .spawn()
        .unwrap();
    let snapshot = harness.wait(|s| {
        s.jobs.iter().any(|job| {
            job.fast == bazelqueue::protocol::FastLane::Admitted
                && job.state == "finished"
                && job.code == Some(0)
        })
    });
    assert!(
        snapshot
            .jobs
            .iter()
            .any(|job| job.state == "running" && job.request.workspace.ends_with("busy")),
        "the build holding the queue was still running"
    );
    let output = fast.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("at once: Bazel reports nothing to rebuild"),
        "{stderr}"
    );
    assert_eq!(emulated_log(&fresh), ["run", "check", "run"]);
    let summaries: Vec<bazelqueue::summary::Summary> =
        fs::read_dir(harness.paths.root.join("runs"))
            .unwrap()
            .filter_map(|entry| fs::read(entry.unwrap().path()).ok())
            .filter_map(|bytes| serde_json::from_slice(&bytes).ok())
            .collect();
    assert_eq!(
        summaries.iter().filter(|summary| summary.fast_lane).count(),
        1
    );

    fs::write(fresh.join("check"), "1").unwrap();
    let key = estimate_key(&harness, "fresh");
    keep_the_mac_busy(&mut harness);
    for wall in [300.0, 300.0] {
        bazelqueue::estimate::record_wall(&harness.paths.root, &key, wall).unwrap();
        bazelqueue::estimate::record(&harness.paths.root, &key, 9000).unwrap();
    }
    let mut stale = emulated_bazel(&harness, "fresh", &["build", "//:x"])
        .spawn()
        .unwrap();
    let declined = harness.wait(|s| {
        s.jobs.iter().any(|job| {
            job.state == "queued" && job.fast == bazelqueue::protocol::FastLane::Declined
        })
    });
    assert_eq!(emulated_log(&fresh), ["run", "check", "run", "check"]);
    let waiting = declined
        .jobs
        .iter()
        .find(|job| job.state == "queued")
        .unwrap();
    assert!(
        waiting.request.prepared,
        "a declined check keeps its preparation"
    );
    running.write_all(b"F").unwrap();
    assert!(stale.wait().unwrap().success());
    assert_eq!(
        emulated_log(&fresh),
        ["run", "check", "run", "check", "run"]
    );

    let mut config = Config::load(&harness.paths).unwrap();
    config.fast_lane_slots = 0;
    config.save(&harness.paths).unwrap();
    fs::write(fresh.join("check"), "0").unwrap();
    finished_ok(&mut emulated_bazel(&harness, "fresh", &["build", "//:x"]));
    assert_eq!(
        emulated_log(&fresh),
        ["run", "check", "run", "check", "run", "run"],
        "no fast lane slots means no check"
    );
}

/// Starts nothing beside the running build, while up-to-date checks go on.
fn keep_the_mac_busy(harness: &mut Harness) {
    let sample = serde_json::json!({"pressure":1,"total_mib":65536,"available_mib":9000,"swap_in_bytes":0,"swap_out_bytes":0,"swap_used_mib":0,"disk_free_mib":1048576,"load_per_cpu":7.0});
    platform::atomic_write(
        &harness.paths.root.join("resources.json"),
        &serde_json::to_vec(&sample).unwrap(),
    )
    .unwrap();
    harness.wait(|s| s.resources.as_ref().and_then(|r| r.limit) == Some(Limit::Busy));
}

fn estimate_key(harness: &Harness, name: &str) -> String {
    let config = Config::load(&harness.paths).unwrap();
    let workspace = harness.root.path().join(name).canonicalize().unwrap();
    let invocation = bazelqueue::bazel::inspect(
        ["build", "//:x"].map(std::ffi::OsString::from).into(),
        &workspace,
        &config,
    );
    bazelqueue::estimate::key(&invocation, &workspace)
}

#[test]
fn a_target_that_finished_in_seconds_before_runs_in_the_fast_lane_without_a_check() {
    let mut harness = Harness::new(1);
    fs::write(
        harness.paths.root.join("resources.json"),
        r#"{"pressure":1,"total_mib":65536,"available_mib":32768,"swap_in_bytes":0,"swap_out_bytes":0,"swap_used_mib":0,"disk_free_mib":1048576}"#,
    )
    .unwrap();
    let busy = emulated_workspace(&harness, "busy");
    let fresh = emulated_workspace(&harness, "fresh");
    fs::write(fresh.join("check"), "1").unwrap();
    finished_ok(&mut emulated_bazel(&harness, "fresh", &["build", "//:x"]));

    let key = estimate_key(&harness, "fresh");
    for wall in [1.0, 2.0] {
        bazelqueue::estimate::record_wall(&harness.paths.root, &key, wall).unwrap();
    }

    let holder = UnixListener::bind(harness.sockets.path().join("busy.sock")).unwrap();
    fs::write(
        busy.join("hold"),
        holder
            .local_addr()
            .unwrap()
            .as_pathname()
            .unwrap()
            .as_os_str()
            .as_encoded_bytes(),
    )
    .unwrap();
    let child = emulated_bazel(&harness, "busy", &["build", "//:x"])
        .spawn()
        .unwrap();
    harness.children.push(child);
    let mut running = Harness::accepted(&holder);

    let fast = emulated_bazel(&harness, "fresh", &["build", "//:x"])
        .spawn()
        .unwrap();
    let snapshot = harness.wait(|s| {
        s.jobs.iter().any(|job| {
            job.fast == bazelqueue::protocol::FastLane::Admitted
                && job.state == "finished"
                && job.code == Some(0)
        })
    });
    assert!(
        snapshot
            .jobs
            .iter()
            .any(|job| job.state == "running" && job.request.workspace.ends_with("busy")),
        "the build holding the queue was still running"
    );
    let output = fast.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(
        emulated_log(&fresh),
        ["run", "run"],
        "a stale answer was never asked for"
    );
    running.write_all(b"F").unwrap();
}

/// A `bazel run` of a long program, in a queue with a single slot: builds, the
/// program's own among them, must finish while the program is still alive.
fn run_program_leaves_the_slot_to_builds(version: &str, flags: &[&str]) {
    let mut harness = Harness::new(1);
    let program = emulated_workspace(&harness, "program");
    let other = emulated_workspace(&harness, "other");
    fs::write(
        harness.root.path().join("program/.bazelversion"),
        format!("{version}\n"),
    )
    .unwrap();
    let holder = UnixListener::bind(harness.sockets.path().join("program.sock")).unwrap();
    fs::write(
        program.join("hold"),
        holder
            .local_addr()
            .unwrap()
            .as_pathname()
            .unwrap()
            .as_os_str()
            .as_encoded_bytes(),
    )
    .unwrap();
    let mut arguments = vec!["run"];
    arguments.extend(flags);
    arguments.push("//:x");
    let mut run = emulated_bazel(&harness, "program", &arguments);
    run.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut run = run.spawn().unwrap();
    let mut stdin = run.stdin.take().unwrap();
    let mut target = Harness::accepted(&holder);
    fs::remove_file(program.join("hold")).unwrap();

    for name in ["program", "other"] {
        let build = emulated_bazel(&harness, name, &["build", "//:x"])
            .spawn()
            .unwrap();
        harness.children.push(build);
    }
    let snapshot = harness.wait(|s| {
        s.jobs
            .iter()
            .filter(|job| job.state == "finished" && job.request.command == "build")
            .count()
            == 2
    });
    assert!(
        snapshot
            .jobs
            .iter()
            .any(|job| job.request.command == "run" && !job.terminal()),
        "the program was still running"
    );
    assert_eq!(emulated_log(&other), ["run"]);

    target.write_all(b"F").unwrap();
    stdin.write_all(b"payload").unwrap();
    drop(stdin);
    let output = run.wait_with_output().unwrap();
    assert_eq!(output.stdout, b"payload");
    assert_eq!(output.status.code(), Some(3));
}

#[test]
fn a_managed_run_leaves_the_slot_while_its_program_runs() {
    run_program_leaves_the_slot_to_builds("8.4.2", &[]);
}

#[test]
fn a_run_on_an_unsupported_bazel_leaves_the_slot_while_its_program_runs() {
    run_program_leaves_the_slot_to_builds("7.6.1", &[]);
}

#[test]
fn a_run_with_its_own_resource_flags_leaves_the_slot_while_its_program_runs() {
    run_program_leaves_the_slot_to_builds("8.4.2", &["--local_cpu_resources=2"]);
}

fn native_backend() -> PathBuf {
    PathBuf::from(
        std::env::var_os("BAZELQUEUE_TEST_BAZEL")
            .expect("set BAZELQUEUE_TEST_BAZEL to the real Bazel/Bazelisk executable"),
    )
}
const NATIVE_MODULE: &str = "module(name=\"queue_contract\")\n";

fn native_shared() -> &'static Path {
    Path::new(env!("CARGO_TARGET_TMPDIR"))
}
fn native_fetch_args() -> [OsString; 2] {
    [
        format!(
            "--repository_cache={}",
            native_shared().join("bazel-repository-cache").display()
        )
        .into(),
        "--incompatible_autoload_externally=".into(),
    ]
}
fn native_version() -> String {
    std::env::var("BAZELQUEUE_TEST_VERSION").unwrap_or_else(|_| "8.4.2".into())
}
/// The module lockfile of the native workspace, resolved once per Bazel version by a test run
/// that also fills the shared repository cache (Bazel 9 tests need rules_shell). With both a
/// fresh workspace builds and tests without the registry or GitHub.
fn native_lockfile() -> PathBuf {
    let lockfile = native_shared()
        .join("bazel-lockfiles")
        .join(format!("{}.lock", native_version()));
    if lockfile.exists() {
        return lockfile;
    }
    let seed = common::scratch("bqe-seed-");
    let workspace = seed.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    fs::write(workspace.join("MODULE.bazel"), NATIVE_MODULE).unwrap();
    fs::write(
        workspace.join(".bazelversion"),
        format!("{}\n", native_version()),
    )
    .unwrap();
    fs::write(
        workspace.join("seed.bzl"),
        "def _impl(ctx):\n    out = ctx.actions.declare_file(\"seed.sh\")\n    ctx.actions.write(out, \"#!/bin/sh\\n\", is_executable = True)\n    return [DefaultInfo(executable = out)]\n\nseed_test = rule(_impl, test = True)\n",
    )
    .unwrap();
    fs::write(
        workspace.join("BUILD.bazel"),
        "load(\":seed.bzl\", \"seed_test\")\nseed_test(name=\"seed\")\n",
    )
    .unwrap();
    let startup = [
        OsString::from("--ignore_all_rc_files"),
        format!("--output_user_root={}", seed.path().join("cache").display()).into(),
        "--max_idle_secs=5".into(),
    ];
    let built = Command::new(native_backend())
        .args(&startup)
        .arg("test")
        .args(native_fetch_args())
        .arg("//:seed")
        .current_dir(&workspace)
        .status()
        .unwrap();
    Command::new(native_backend())
        .args(&startup)
        .arg("shutdown")
        .current_dir(&workspace)
        .status()
        .unwrap();
    assert!(built.success(), "seeding the native module lockfile failed");
    fs::create_dir_all(lockfile.parent().unwrap()).unwrap();
    let partial = lockfile.with_extension("partial");
    fs::copy(workspace.join("MODULE.bazel.lock"), &partial).unwrap();
    fs::rename(&partial, &lockfile).unwrap();
    lockfile
}
/// Rule autoloading would fetch rules_java, rules_shell, rules_python and rules_cc from GitHub
/// for every fresh output base; without it the workspace needs only `platforms`, cached once.
fn native_args(harness: &Harness, command: &str) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "--ignore_all_rc_files".into(),
        format!(
            "--output_user_root={}",
            harness.root.path().join("native-cache").display()
        )
        .into(),
        "--host_jvm_args=-Xmx256m".into(),
        "--max_idle_secs=10".into(),
        command.into(),
    ];
    if command != "shutdown" {
        args.extend(native_fetch_args());
    }
    args
}
fn native_workspace(harness: &Harness, extra: &str) {
    let workspace = harness.root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    fs::write(workspace.join("MODULE.bazel"), NATIVE_MODULE).unwrap();
    fs::copy(native_lockfile(), workspace.join("MODULE.bazel.lock")).unwrap();
    fs::write(
        workspace.join(".bazelversion"),
        format!("{}\n", native_version()),
    )
    .unwrap();
    fs::write(
        workspace.join("BUILD.bazel"),
        format!("genrule(name=\"hello\",outs=[\"hello.txt\"],cmd=\"echo hello > $@\")\n{extra}"),
    )
    .unwrap();
    let mut config = Config::load(&harness.paths).unwrap();
    config.backend = native_backend();
    config.managed = true;
    config.save(&harness.paths).unwrap();
}
fn native_command(harness: &Harness, args: Vec<OsString>) -> Command {
    let shim = harness.root.path().join("bazelisk");
    if !shim.exists() {
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_bazelqueue"), &shim).unwrap();
    }
    let mut command = Command::new(shim);
    command
        .args(args)
        .env("BAZELQUEUE_HOME", &harness.paths.root)
        .env("BAZELQUEUE_SOCKET", &harness.paths.socket)
        .env("HOME", harness.root.path())
        .current_dir(harness.root.path().join("workspace"));
    command
}

#[test]
#[ignore = "requires BAZELQUEUE_TEST_BAZEL; real Bazel in an isolated workspace"]
fn native_build_and_authenticated_idle_probe() {
    let mut harness = Harness::new(1);
    native_workspace(&harness, "");
    let mut args = native_args(&harness, "build");
    args.extend(["//:hello".into(), "--jobs=12".into()]);
    let output = native_command(&harness, args).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let snapshot = harness.wait(|s| s.jobs.iter().any(|job| job.state == "finished"));
    let server = snapshot
        .jobs
        .iter()
        .find_map(|job| job.server.as_ref())
        .unwrap();
    assert_eq!(server.version, native_version());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    assert!(
        runtime
            .block_on(bazelqueue::native_server::idle(server))
            .unwrap()
    );
}

#[test]
#[ignore = "requires BAZELQUEUE_TEST_BAZEL; real Bazel in an isolated workspace"]
fn native_up_to_date_build_skips_a_full_queue_and_an_edited_one_waits() {
    let mut harness = Harness::new(1);
    fs::write(
        harness.paths.root.join("resources.json"),
        r#"{"pressure":1,"total_mib":65536,"available_mib":9000,"swap_in_bytes":0,"swap_out_bytes":0,"swap_used_mib":0,"disk_free_mib":1048576}"#,
    )
    .unwrap();
    native_workspace(&harness, "");
    let build = |harness: &Harness| {
        let mut args = native_args(harness, "build");
        args.push("//:hello".into());
        native_command(harness, args)
    };
    let first = build(&harness).output().unwrap();
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );

    let holder = harness.spawn_hold("holder");
    let mut running = Harness::accepted(&holder);
    let fast = build(&harness).stderr(Stdio::piped()).spawn().unwrap();
    harness.wait(|s| {
        s.jobs
            .iter()
            .any(|job| job.fast == bazelqueue::protocol::FastLane::Admitted && job.terminal())
    });
    let output = fast.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("at once: Bazel reports nothing to rebuild"),
        "{stderr}"
    );

    let workspace = harness
        .root
        .path()
        .join("workspace")
        .canonicalize()
        .unwrap();
    let mut args = native_args(&harness, "build");
    args.push("//:hello".into());
    let invocation =
        bazelqueue::bazel::inspect(args, &workspace, &Config::load(&harness.paths).unwrap());
    let key = bazelqueue::estimate::key(&invocation, &workspace);
    keep_the_mac_busy(&mut harness);
    for wall in [300.0, 300.0] {
        bazelqueue::estimate::record_wall(&harness.paths.root, &key, wall).unwrap();
        bazelqueue::estimate::record(&harness.paths.root, &key, 9000).unwrap();
    }
    fs::write(
        harness.root.path().join("workspace/BUILD.bazel"),
        "genrule(name=\"hello\",outs=[\"hello.txt\"],cmd=\"echo edited > $@\")\n",
    )
    .unwrap();
    let edited = build(&harness).stderr(Stdio::piped()).spawn().unwrap();
    harness.wait(|s| {
        s.jobs.iter().any(|job| {
            job.state == "queued" && job.fast == bazelqueue::protocol::FastLane::Declined
        })
    });
    running.write_all(b"F").unwrap();
    let output = edited.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(!stderr.contains("at once"), "{stderr}");
    assert_eq!(
        fs::read_to_string(harness.root.path().join("workspace/bazel-bin/hello.txt")).unwrap(),
        "edited\n"
    );
    assert!(
        native_command(&harness, native_args(&harness, "shutdown"))
            .status()
            .unwrap()
            .success()
    );
}

#[test]
#[ignore = "requires BAZELQUEUE_TEST_BAZEL; real Bazel in an isolated workspace"]
fn native_failed_tests_and_targets_are_summarized_with_their_logs() {
    let harness = Harness::new(1);
    native_workspace(
        &harness,
        "load(\":script_test.bzl\", \"script_test\")\nscript_test(name=\"passes\", code=0)\nscript_test(name=\"fails\", code=1)\ngenrule(name=\"broken\", outs=[\"broken.txt\"], cmd=\"exit 1\")\n",
    );
    fs::write(
        harness.root.path().join("workspace/script_test.bzl"),
        "def _impl(ctx):\n    out = ctx.actions.declare_file(ctx.label.name + \".sh\")\n    ctx.actions.write(out, \"#!/bin/sh\\necho ran\\nexit %d\\n\" % ctx.attr.code, is_executable = True)\n    return [DefaultInfo(executable = out)]\n\nscript_test = rule(_impl, test = True, attrs = {\"code\": attr.int()})\n",
    )
    .unwrap();
    let mut args = native_args(&harness, "test");
    args.extend([
        "//:passes".into(),
        "//:fails".into(),
        "//:broken".into(),
        "--keep_going".into(),
    ]);
    let output = native_command(&harness, args).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    let block: Vec<_> = stderr
        .lines()
        .skip_while(|line| !line.starts_with("bazelqueue: finished "))
        .collect();
    assert!(
        block[0].contains(" exit=1 BUILD_FAILURE ") && block[0].ends_with(" failed=2"),
        "{stderr}"
    );
    let failing = block
        .iter()
        .find_map(|line| line.strip_prefix("bazelqueue: FAILED //:fails FAILED log="))
        .unwrap_or_else(|| panic!("{stderr}"));
    assert!(fs::read_to_string(failing).unwrap().contains("ran"));
    assert!(
        block.contains(&"bazelqueue: FAILED //:broken (build)"),
        "{stderr}"
    );
    assert!(block.last().unwrap().starts_with("bazelqueue: summary "));
    let runs = harness.paths.root.join("runs");
    let left: Vec<_> = fs::read_dir(&runs)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(
        left.iter().all(|name| !name.ends_with(".bep.json")),
        "{left:?}"
    );
}

#[test]
#[ignore = "requires BAZELQUEUE_TEST_BAZEL; real Bazel in an isolated workspace"]
fn native_run_preserves_arguments_and_target_exit_nine() {
    let mut harness = Harness::new(1);
    native_workspace(
        &harness,
        r#"genrule(name="runner",outs=["runner.sh"],executable=True,cmd="echo '#!/bin/sh' > $@; echo 'printf \"%s\\n\" \"$$@\"' >> $@; echo 'exit 9' >> $@; chmod +x $@")"#,
    );
    let mut args = native_args(&harness, "run");
    args.extend([
        "//:runner".into(),
        "--".into(),
        "one".into(),
        "two words".into(),
    ]);
    let output = native_command(&harness, args).output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(9),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"one\ntwo words\n");
    harness.wait(|s| {
        s.jobs
            .iter()
            .any(|job| job.state == "finished" && job.code == Some(9))
    });
}

#[test]
#[ignore = "requires BAZELQUEUE_TEST_BAZEL; real Bazel in an isolated workspace"]
fn native_guardian_loss_holds_capacity_until_client_and_server_finish() {
    let mut harness = Harness::new(1);
    let socket = harness.sockets.path().join("action.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    native_workspace(
        &harness,
        &format!(
            "genrule(name=\"held\",outs=[\"held.txt\"],tags=[\"local\"],cmd=\"{} hold {}; /usr/bin/head -c 131072 /dev/zero >&2; echo done > $@\")",
            env!("CARGO_BIN_EXE_fixture-backend"),
            socket.display()
        ),
    );
    let mut args = native_args(&harness, "build");
    args.push("//:held".into());
    let native_log = harness.root.path().join("native.log");
    let child = native_command(&harness, args)
        .stdout(Stdio::null())
        .stderr(Stdio::from(fs::File::create(&native_log).unwrap()))
        .spawn()
        .unwrap();
    harness.children.push(child);
    eprintln!("before native action barrier: {:?}", harness.snapshot());
    let mut action = Harness::accepted(&listener);
    let snapshot = harness.wait(|s| s.jobs.iter().any(|job| job.state == "running"));
    let job = &snapshot.jobs[0];
    let owner = job.request.owner.pid;
    let server = job.server.as_ref().unwrap().clone();
    let _resume = ResumeOnDrop(server.identity.clone());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    assert!(
        !runtime
            .block_on(bazelqueue::native_server::idle(&server))
            .unwrap()
    );
    platform::signal_pid(owner, libc::SIGKILL);
    harness.wait(|s| s.jobs[0].state == "quarantined");
    let next = harness.spawn_hold("next");
    let waiting = harness.wait(|s| s.jobs.iter().any(|job| job.state == "queued"));
    assert_eq!(waiting.jobs[0].state, "quarantined");
    action.write_all(b"F").unwrap();
    eprintln!(
        "released native action; before successor barrier: {:?}",
        harness.snapshot()
    );
    let mut admitted = Harness::accepted(&next);
    admitted.write_all(b"F").unwrap();
    assert!(fs::metadata(&native_log).unwrap().len() >= 131072);
    assert!(
        runtime
            .block_on(bazelqueue::native_server::idle(&server))
            .unwrap()
    );
}

#[test]
#[ignore = "requires BAZELQUEUE_TEST_BAZEL; real Bazel in an isolated workspace"]
fn native_unresponsive_orphan_finishes_and_admits_its_successor() {
    let mut harness = Harness::new(1);
    native_workspace(&harness, "");
    let mut args = native_args(&harness, "build");
    args.push("//:hello".into());
    assert!(
        native_command(&harness, args)
            .output()
            .unwrap()
            .status
            .success()
    );
    let mut job = harness
        .wait(|s| {
            s.jobs
                .iter()
                .any(|job| job.terminal() && job.server.is_some())
        })
        .jobs
        .into_iter()
        .find(|job| job.server.is_some())
        .unwrap();
    let server = job.server.as_ref().unwrap().clone();
    platform::signal_pid(server.identity.pid, libc::SIGSTOP);
    let _resume = ResumeOnDrop(server.identity.clone());
    // Simulate guardian death after client completion, before its durable result.
    fs::remove_file(bazelqueue::summary::location(&harness.paths, &job.request.id).unwrap())
        .unwrap();
    job.state = "quarantined".into();
    job.code = None;
    job.reason = None;
    bazelqueue::store::Store::open(&harness.paths)
        .unwrap()
        .save(&job)
        .unwrap();
    let successor = harness.spawn_hold("successor");
    let mut admitted = Harness::accepted(&successor);
    let recovered = harness.snapshot().unwrap();
    assert_eq!(recovered.jobs[0].state, "finished");
    assert_eq!(recovered.jobs[0].code, Some(125));
    assert!(
        recovered.jobs[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("unresponsive orphan server")
    );
    assert!(!platform::alive(&server.identity));
    let output = harness.command().arg("status").output().unwrap();
    let status = String::from_utf8(output.stdout).unwrap();
    assert!(status.contains("failed build exit=125"), "{status}");
    assert!(status.contains("unresponsive orphan server"));
    let output = harness
        .command()
        .args(["wait", &job.request.id])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(125));
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .contains("unresponsive orphan server")
    );
    admitted.write_all(b"F").unwrap();
}

#[test]
#[ignore = "requires BAZELQUEUE_TEST_BAZEL; real Bazel in an isolated workspace"]
fn native_idle_quarantine_releases_while_guardian_is_paused_and_ignores_late_finish() {
    let mut harness = Harness::new(1);
    let socket = harness.sockets.path().join("action.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    native_workspace(
        &harness,
        &format!(
            "genrule(name=\"held\",outs=[\"held.txt\"],tags=[\"local\"],cmd=\"{} hold {}; echo done > $@\")",
            env!("CARGO_BIN_EXE_fixture-backend"),
            socket.display()
        ),
    );
    let mut args = native_args(&harness, "build");
    args.push("//:held".into());
    let child = native_command(&harness, args)
        .stdout(Stdio::null())
        .stderr(Stdio::from(
            fs::File::create(harness.root.path().join("native.log")).unwrap(),
        ))
        .spawn()
        .unwrap();
    harness.children.push(child);
    let mut action = Harness::accepted(&listener);
    let mut job = harness
        .wait(|s| s.jobs.iter().any(|job| job.state == "running"))
        .jobs[0]
        .clone();
    platform::signal_pid(job.request.owner.pid, libc::SIGSTOP);
    let _resume = ResumeOnDrop(job.request.owner.clone());
    job.state = "quarantined".into();
    bazelqueue::store::Store::open(&harness.paths)
        .unwrap()
        .save(&job)
        .unwrap();
    let next = harness.spawn_hold("next");
    harness.wait(|s| s.jobs.iter().any(|job| job.state == "queued"));
    assert!(next.accept().is_err());
    assert!(platform::alive(job.child.as_ref().unwrap()));
    action.write_all(b"F").unwrap();
    let mut admitted = Harness::accepted(&next);
    assert!(platform::alive(&job.request.owner));
    let recovered = harness.snapshot().unwrap();
    assert_eq!(recovered.jobs[0].state, "finished");
    assert_eq!(recovered.jobs[0].code, Some(125));
    platform::signal_pid(job.request.owner.pid, libc::SIGCONT);
    assert!(harness.children[0].wait().unwrap().success());
    let late = harness.snapshot().unwrap();
    assert_eq!(late.jobs[0].state, "finished");
    assert_eq!(late.jobs[0].code, Some(125));
    let output = harness
        .command()
        .args(["wait", &job.request.id])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(125));
    let waited = String::from_utf8(output.stdout).unwrap();
    assert!(waited.contains("native server verified idle"));
    assert!(!waited.contains("SUCCESS"), "{waited}");
    admitted.write_all(b"F").unwrap();
}

#[test]
fn retirement_leaf_proof_refuses_a_live_child_without_signalling_it() {
    // Unix socket paths have a small native bound; TMPDIR may be a long
    // worktree path. Keep this isolated process fixture beside the harnesses.
    let root = common::sockets();
    let listener = UnixListener::bind(root.path().join("child.sock")).unwrap();
    let mut parent = Command::new(env!("CARGO_BIN_EXE_fixture-backend"))
        .arg("tree-hold")
        .arg(listener.local_addr().unwrap().as_pathname().unwrap())
        .spawn()
        .unwrap();
    let mut child = Harness::accepted(&listener);
    let identity = platform::identity(parent.id()).unwrap();
    let _resume = ResumeOnDrop(identity.clone());
    platform::signal_verified(&identity, libc::SIGSTOP).unwrap();
    loop {
        if let Some(leaf) = platform::stopped_leaf(&identity).unwrap() {
            assert!(!leaf);
            break;
        }
        std::thread::yield_now();
    }
    child.write_all(b"F").unwrap();
    platform::signal_verified(&identity, libc::SIGCONT).unwrap();
    assert!(parent.wait().unwrap().success());
    let stale = platform::Identity {
        pid: std::process::id(),
        birth: "stale".into(),
    };
    assert!(!platform::signal_verified(&stale, libc::SIGKILL).unwrap());
}

fn until(condition: impl FnMut() -> bool) {
    until_within(Duration::from_secs(30), condition);
}
fn until_within(limit: Duration, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !condition() {
        assert!(Instant::now() < deadline, "condition timed out");
        std::thread::yield_now();
    }
}

#[test]
fn only_processes_a_dead_build_left_behind_are_closed() {
    let harness = Harness::new(1);
    let state = &harness.paths.root;
    let install = |relative: &str| {
        let path = state.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::copy(env!("CARGO_BIN_EXE_fixture-backend"), &path).unwrap();
        path
    };
    let dead = install("dead/execroot/_main/bazel-out/opt/bin/accept");
    let live = install("live/execroot/_main/bazel-out/opt/bin/accept");
    let foreign = install("tools/accept");
    fs::create_dir_all(state.join("live/server")).unwrap();
    fs::write(
        state.join("live/server/server.pid.txt"),
        std::process::id().to_string(),
    )
    .unwrap();

    let socket = harness.sockets.path().join("orphans.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let start = |program: &Path, orphaned: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_fixture-backend"));
        if orphaned {
            command.arg("orphan").arg(program);
        } else {
            command = Command::new(program);
        }
        let child = command.arg("hold").arg(&socket).spawn().unwrap();
        (KillOnDrop(child), Harness::accepted(&listener))
    };
    let mut running_build = start(&dead, false);
    let mut with_server = start(&live, true);
    let mut not_bazel = start(&foreign, true);
    for launcher in [&mut with_server, &mut not_bazel] {
        assert!(launcher.0.0.wait().unwrap().success());
    }
    let (mut launcher, mut left_behind) = start(&dead, true);
    assert!(launcher.0.wait().unwrap().success());

    left_behind
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    assert_eq!(left_behind.read(&mut [0]).unwrap(), 0, "still running");
    until(|| harness.snapshot().is_some_and(|s| s.reaped == 1));
    for (name, (_, stream)) in [
        ("a running build", &mut running_build),
        ("a base with a server", &mut with_server),
        ("a program outside Bazel", &mut not_bazel),
    ] {
        stream.set_nonblocking(true).unwrap();
        let error = stream.read(&mut [0]).expect_err(name);
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock, "{name}");
    }
    let status = harness.command().arg("status").output().unwrap();
    assert!(
        String::from_utf8_lossy(&status.stdout).contains("Closed 1 orphaned build processes"),
        "{status:?}"
    );
}

/// The chain a Bazel action leaves running: a tool of the install base, far from
/// the output base, over build products it starts by their relative paths.
#[test]
fn a_build_action_left_behind_is_closed_after_its_output_base_is_deleted() {
    let harness = Harness::new(1);
    let state = &harness.paths.root;
    let install = |relative: &str| {
        let path = state.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::copy(env!("CARGO_BIN_EXE_fixture-backend"), &path).unwrap();
        path
    };
    let launcher = install("root/install/0123456789abcdef0123456789abcdef/process-wrapper");
    let foreign = install("tools/server");
    for base in ["dead", "live"] {
        install(&format!(
            "{base}/execroot/_main/bazel-out/bin/process_wrapper"
        ));
        install(&format!(
            "{base}/execroot/_main/bazel-out/bin/clippy-driver"
        ));
        fs::create_dir_all(state.join(base).join("server")).unwrap();
        fs::write(
            state.join(base).join("server/server.pid.txt"),
            std::process::id().to_string(),
        )
        .unwrap();
    }

    let socket = harness.sockets.path().join("actions.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let start = |base: &str, levels: &[&Path], orphaned: bool| {
        let mut command = if orphaned {
            let mut command = Command::new(env!("CARGO_BIN_EXE_fixture-backend"));
            command.arg("orphan").arg(levels[0]);
            command
        } else {
            Command::new(levels[0])
        };
        for level in &levels[1..] {
            command.arg("wrap").arg(&socket).arg(level);
        }
        command
            .arg("hold")
            .arg(&socket)
            .current_dir(state.join(base).join("execroot/_main"));
        let mut child = command.spawn().unwrap();
        if orphaned {
            assert!(child.wait().unwrap().success());
        }
        let streams: Vec<_> = levels
            .iter()
            .map(|_| {
                let stream = Harness::accepted(&listener);
                // macOS rejects this once the peer is gone, so set it while it lives.
                stream
                    .set_read_timeout(Some(Duration::from_secs(30)))
                    .unwrap();
                stream
            })
            .collect();
        (KillOnDrop(child), streams)
    };
    let tool = Path::new("bazel-out/bin/process_wrapper");
    let compiler = Path::new("bazel-out/bin/clippy-driver");
    let action: &[&Path] = &[&launcher, tool, compiler];
    let mut running = start("dead", action, false);
    let mut with_server = start("live", action, true);
    let mut not_bazel = start("dead", &[&foreign], true);
    let mut left_behind = start("dead", action, true);
    let mut without_launcher = start("dead", &[tool], true);
    // Only the orphaned base loses its server, and its folder with it.
    fs::remove_dir_all(state.join("dead")).unwrap();

    for stream in left_behind.1.iter_mut().chain(&mut without_launcher.1) {
        assert_eq!(stream.read(&mut [0]).unwrap(), 0, "still running");
    }
    until(|| harness.snapshot().is_some_and(|s| s.reaped == 2));
    for (name, (_, streams)) in [
        ("an action of a running server", &mut running),
        ("an action of a base with a server", &mut with_server),
        ("a program Bazel did not start", &mut not_bazel),
    ] {
        for stream in streams {
            stream.set_nonblocking(true).unwrap();
            let error = stream.read(&mut [0]).expect_err(name);
            assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock, "{name}");
        }
    }
}

#[test]
fn established_clients_counts_the_command_port_and_not_outbound_connections() {
    let root = common::sockets();
    let listener = UnixListener::bind(root.path().join("tcp.sock")).unwrap();
    let cache = std::net::TcpListener::bind("[::1]:0").unwrap();
    let mut server = FakeServer(
        Command::new(env!("CARGO_BIN_EXE_fixture-backend"))
            .arg("tcp")
            .arg(listener.local_addr().unwrap().as_pathname().unwrap())
            .arg(cache.local_addr().unwrap().port().to_string())
            .spawn()
            .unwrap(),
    );
    let mut control = Harness::accepted(&listener);
    let mut port = [0; 2];
    control.read_exact(&mut port).unwrap();
    let identity = platform::identity(server.0.id()).unwrap();
    assert_eq!(platform::established_clients(&identity), Some(0));
    let client = std::net::TcpStream::connect(("::1", u16::from_be_bytes(port))).unwrap();
    until(|| platform::established_clients(&identity) == Some(1));
    drop(client);
    until(|| platform::established_clients(&identity) == Some(0));
    control.write_all(b"F").unwrap();
    assert!(server.0.wait().unwrap().success());
    assert_eq!(platform::established_clients(&identity), None);
}

#[test]
fn killing_a_tree_reaches_every_descendant_through_its_identity() {
    let root = common::sockets();
    let listener = UnixListener::bind(root.path().join("child.sock")).unwrap();
    let mut parent = FakeServer(
        Command::new(env!("CARGO_BIN_EXE_fixture-backend"))
            .arg("tree-hold")
            .arg(listener.local_addr().unwrap().as_pathname().unwrap())
            .spawn()
            .unwrap(),
    );
    let mut child = Harness::accepted(&listener);
    child
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let identity = platform::identity(parent.0.id()).unwrap();
    let members = platform::descendants(&identity).unwrap();
    assert_eq!(members.len(), 1);
    platform::signal_verified(&identity, libc::SIGSTOP).unwrap();
    until(|| matches!(platform::stopped_leaf(&identity), Ok(Some(false))));
    platform::kill_tree(&identity).unwrap();
    assert_killed(&mut parent);
    assert_eq!(child.read(&mut [0]).unwrap(), 0);
    assert!(!platform::alive(&members[0]));
    assert_eq!(platform::descendants(&identity), None);
}

const STALL_WINDOW_MS: u64 = 60_000;

fn silent(at_ms: u64) -> Reading {
    Reading {
        at_ms,
        log: Some(Fingerprint::default()),
        children: Some(0),
        cpu_ms: Some(0),
        clients: Some(0),
        ..Reading::default()
    }
}

/// Hands the coordinator a virtual reading and waits until it has judged it.
fn look(harness: &Harness, reading: Reading) {
    platform::atomic_write(
        &harness.paths.root.join("stall.json"),
        &serde_json::to_vec(&reading).unwrap(),
    )
    .unwrap();
    let judged = reading.at_ms.to_string();
    until(|| {
        fs::read_to_string(harness.paths.root.join("stall-read")).is_ok_and(|at| at == judged)
    });
}

/// A process with a Bazel server's argv, recorded by `info` as the job's server.
struct FakeServer(Child);
fn assert_killed(server: &mut FakeServer) {
    let mut status = None;
    until(|| {
        status = server.0.try_wait().unwrap();
        status.is_some()
    });
    assert_eq!(status.unwrap().signal(), Some(libc::SIGKILL));
}
fn finished(mut client: Child) -> std::process::Output {
    until(|| client.try_wait().unwrap().is_some());
    client.wait_with_output().unwrap()
}
impl Drop for FakeServer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn stalling_server(harness: &mut Harness, name: &str) -> (FakeServer, PathBuf) {
    stalling_tree(harness, name, None)
}
fn stalling_tree(harness: &mut Harness, name: &str, child: Option<&Path>) -> (FakeServer, PathBuf) {
    let state = emulated_workspace(harness, name);
    let workspace = harness.root.path().join(name);
    let server = Command::new(env!("CARGO_BIN_EXE_fixture-backend"))
        .arg("server")
        .arg(child.unwrap_or(Path::new("")))
        .arg(format!("--workspace_directory={}", workspace.display()))
        .arg(format!(
            "--output_base={}",
            state.join("output_base").display()
        ))
        .spawn()
        .unwrap();
    fs::write(state.join("server_pid"), server.id().to_string()).unwrap();
    let mut config = Config::load(&harness.paths).unwrap();
    config.stall_minutes = (STALL_WINDOW_MS / 60_000) as u32;
    config.fast_lane_slots = 0;
    config.save(&harness.paths).unwrap();
    platform::atomic_write(
        &harness.paths.root.join("stall.json"),
        &serde_json::to_vec(&silent(0)).unwrap(),
    )
    .unwrap();
    (FakeServer(server), state)
}

fn held_build(
    harness: &mut Harness,
    name: &str,
    state: &Path,
) -> (std::process::Child, UnixStream) {
    let socket = harness.sockets.path().join(format!("{name}.sock"));
    let listener = UnixListener::bind(&socket).unwrap();
    fs::write(state.join("hold"), socket.to_str().unwrap()).unwrap();
    let client = emulated_bazel(harness, name, &["build", "//:x"])
        .spawn()
        .unwrap();
    let action = Harness::accepted(&listener);
    harness.wait(|s| {
        s.jobs
            .iter()
            .any(|job| job.state == "running" && job.server.is_some())
    });
    (client, action)
}

#[test]
fn a_stalled_job_fails_as_a_timeout_and_its_server_dies_before_the_slot_is_released() {
    let mut harness = Harness::new(1);
    let (mut server, state) = stalling_server(&mut harness, "hung");
    let (client, _action) = held_build(&mut harness, "hung", &state);
    let next = harness.spawn_hold("next");
    harness.wait(|s| s.jobs.iter().any(|job| job.state == "queued"));
    look(&harness, silent(0));
    look(&harness, silent(STALL_WINDOW_MS));

    let output = finished(client);
    assert_eq!(output.status.code(), Some(bazelqueue::stall::EXIT_CODE));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("exit=124 TIMEOUT"), "{stderr}");
    assert_killed(&mut server);

    let mut admitted = Harness::accepted(&next);
    let done = harness.wait(|s| s.jobs[0].terminal());
    assert_eq!(done.jobs[0].state, "finished");
    assert_eq!(done.jobs[0].code, Some(124));
    assert_eq!(done.jobs[0].stall.unwrap().silent_ms, STALL_WINDOW_MS);
    let waited = harness
        .command()
        .args(["wait", &done.jobs[0].request.id])
        .output()
        .unwrap();
    assert_eq!(waited.status.code(), Some(124));
    assert!(
        String::from_utf8(waited.stdout)
            .unwrap()
            .contains("exit=124 TIMEOUT")
    );
    admitted.write_all(b"F").unwrap();
}

#[test]
fn a_slow_job_that_keeps_reporting_is_never_cut() {
    let mut harness = Harness::new(1);
    let (_server, state) = stalling_server(&mut harness, "slow");
    let (client, mut action) = held_build(&mut harness, "slow", &state);
    for minute in 0..5 {
        look(
            &harness,
            Reading {
                log: Some(Fingerprint {
                    bytes: minute,
                    ..Fingerprint::default()
                }),
                ..silent(minute * STALL_WINDOW_MS)
            },
        );
    }
    let last_output = Some(Fingerprint {
        bytes: 4,
        ..Fingerprint::default()
    });
    look(
        &harness,
        Reading {
            log: last_output,
            cpu_ms: Some(STALL_WINDOW_MS),
            children: Some(1),
            ..silent(6 * STALL_WINDOW_MS)
        },
    );
    look(
        &harness,
        Reading {
            log: None,
            cpu_ms: Some(STALL_WINDOW_MS),
            children: Some(1),
            clients: Some(1),
            ..silent(20 * STALL_WINDOW_MS)
        },
    );
    let snapshot = harness.snapshot().unwrap();
    assert_eq!(snapshot.jobs[0].state, "running");
    assert_eq!(snapshot.jobs[0].stall, None);
    action.write_all(b"F").unwrap();
    assert!(finished(client).status.success());
    let done = harness.wait(|s| s.jobs[0].terminal());
    assert_eq!(done.jobs[0].code, Some(0));
    assert!(platform::alive(
        &done.jobs[0].server.as_ref().unwrap().identity
    ));
}

#[test]
fn a_quarantined_server_that_cannot_be_verified_leaves_once_proven_stalled() {
    let mut harness = Harness::new(1);
    let (mut server, _state) = stalling_server(&mut harness, "orphan");
    finished_ok(&mut emulated_bazel(&harness, "orphan", &["build", "//:x"]));
    let mut job = harness.wait(|s| s.jobs[0].terminal()).jobs.remove(0);
    let identity = job.server.as_ref().unwrap().identity.clone();
    assert_eq!(identity.pid, server.0.id());
    fs::remove_file(bazelqueue::summary::location(&harness.paths, &job.request.id).unwrap())
        .unwrap();
    job.state = "quarantined".into();
    job.code = None;
    job.reason = None;
    bazelqueue::store::Store::open(&harness.paths)
        .unwrap()
        .save(&job)
        .unwrap();
    harness.wait(|s| {
        s.jobs[0]
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("native server could not be verified"))
    });
    let next = harness.spawn_hold("next");
    harness.wait(|s| s.jobs.iter().any(|job| job.state == "queued"));

    look(&harness, silent(0));
    look(
        &harness,
        Reading {
            clients: Some(1),
            ..silent(STALL_WINDOW_MS)
        },
    );
    assert!(platform::alive(&identity));
    look(&harness, silent(2 * STALL_WINDOW_MS));

    assert_killed(&mut server);
    let mut admitted = Harness::accepted(&next);
    let done = harness.snapshot().unwrap();
    assert_eq!(done.jobs[0].state, "finished");
    assert_eq!(done.jobs[0].code, Some(124));
    assert!(done.jobs[0].stall.is_some());
    assert!(
        done.jobs[0]
            .reason
            .as_deref()
            .unwrap()
            .starts_with("no progress")
    );
    admitted.write_all(b"F").unwrap();
}

#[test]
fn a_stalled_server_with_children_dies_with_its_whole_tree() {
    let mut harness = Harness::new(1);
    let socket = harness.sockets.path().join("worker.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (mut server, state) = stalling_tree(&mut harness, "tree", Some(&socket));
    let mut worker = Harness::accepted(&listener);
    worker
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let (client, _action) = held_build(&mut harness, "tree", &state);
    look(&harness, silent(0));
    look(
        &harness,
        Reading {
            children: Some(1),
            ..silent(STALL_WINDOW_MS)
        },
    );
    assert_eq!(finished(client).status.code(), Some(124));
    assert_killed(&mut server);
    assert_eq!(worker.read(&mut [0]).unwrap(), 0);
    assert_eq!(
        harness.wait(|s| s.jobs[0].terminal()).jobs[0].code,
        Some(124)
    );
}

#[test]
fn a_stalled_client_that_lost_its_guardian_dies_with_its_server() {
    let mut harness = Harness::new(1);
    let (mut server, state) = stalling_server(&mut harness, "lost");
    let (_client, mut action) = held_build(&mut harness, "lost", &state);
    let running = harness.snapshot().unwrap().jobs.remove(0);
    platform::signal_pid(running.request.owner.pid, libc::SIGKILL);
    harness.wait(|s| s.jobs[0].state == "quarantined");
    look(
        &harness,
        Reading {
            clients: Some(1),
            ..silent(0)
        },
    );
    look(
        &harness,
        Reading {
            clients: Some(1),
            ..silent(STALL_WINDOW_MS)
        },
    );
    action
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    assert_eq!(action.read(&mut [0]).unwrap(), 0);
    look(&harness, silent(2 * STALL_WINDOW_MS));
    assert_killed(&mut server);
    let done = harness.wait(|s| s.jobs[0].terminal());
    assert_eq!(done.jobs[0].code, Some(124));
    assert!(!done.jobs[0].holds_capacity());
}

#[test]
#[ignore = "requires BAZELQUEUE_TEST_BAZEL; real Bazel in an isolated workspace"]
fn native_stalled_server_with_a_deleted_output_base_dies_and_frees_its_slot() {
    let mut harness = Harness::new(1);
    native_workspace(&harness, "");
    let mut config = Config::load(&harness.paths).unwrap();
    config.stall_minutes = 1;
    config.save(&harness.paths).unwrap();
    let mut args = native_args(&harness, "build");
    args.push("//:hello".into());
    assert!(
        native_command(&harness, args)
            .output()
            .unwrap()
            .status
            .success()
    );
    let mut job = harness
        .wait(|s| {
            s.jobs
                .iter()
                .any(|job| job.terminal() && job.server.is_some())
        })
        .jobs
        .into_iter()
        .find(|job| job.server.is_some())
        .unwrap();
    let server = job.server.as_ref().unwrap().clone();
    platform::signal_pid(server.identity.pid, libc::SIGSTOP);
    let _resume = ResumeOnDrop(server.identity.clone());
    fs::remove_dir_all(Path::new(&server.output_base).join("server")).unwrap();
    // Bazel 9 writes no command.log unless asked to.
    let _ = fs::remove_file(Path::new(&server.output_base).join("command.log"));
    fs::remove_file(bazelqueue::summary::location(&harness.paths, &job.request.id).unwrap())
        .unwrap();
    job.state = "quarantined".into();
    job.code = None;
    job.reason = None;
    bazelqueue::store::Store::open(&harness.paths)
        .unwrap()
        .save(&job)
        .unwrap();
    let successor = harness.spawn_hold("successor");
    until_within(Duration::from_secs(180), || {
        harness
            .snapshot()
            .is_some_and(|snapshot| snapshot.jobs[0].terminal())
    });
    let mut admitted = Harness::accepted(&successor);
    let recovered = harness.snapshot().unwrap();
    assert_eq!(recovered.jobs[0].state, "finished");
    assert_eq!(recovered.jobs[0].code, Some(124), "{:?}", recovered.jobs[0]);
    assert!(recovered.jobs[0].stall.unwrap().orphaned());
    assert!(!platform::alive(&server.identity));
    admitted.write_all(b"F").unwrap();
}

#[test]
#[ignore = "requires BAZELQUEUE_TEST_BAZEL; real Bazel in an isolated workspace"]
fn native_restart_reprobes_a_responsive_server_instead_of_replaying_retirement() {
    let mut harness = Harness::new(1);
    native_workspace(&harness, "");
    let mut args = native_args(&harness, "build");
    args.push("//:hello".into());
    assert!(
        native_command(&harness, args)
            .output()
            .unwrap()
            .status
            .success()
    );
    let mut job = harness
        .wait(|s| {
            s.jobs
                .iter()
                .any(|job| job.terminal() && job.server.is_some())
        })
        .jobs[0]
        .clone();
    let server = job.server.as_ref().unwrap().clone();
    harness.daemon.kill().unwrap();
    harness.daemon.wait().unwrap();
    fs::remove_file(bazelqueue::summary::location(&harness.paths, &job.request.id).unwrap())
        .unwrap();
    job.state = "quarantined".into();
    job.code = None;
    job.retiring_server = Some(server.identity.clone());
    bazelqueue::store::Store::open(&harness.paths)
        .unwrap()
        .save(&job)
        .unwrap();
    let next = harness.spawn_hold("next");
    let mut admitted = Harness::accepted(&next);
    let recovered = harness.snapshot().unwrap();
    assert_eq!(recovered.jobs[0].state, "finished");
    assert!(recovered.jobs[0].retiring_server.is_none());
    assert!(
        recovered.jobs[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("native server verified idle")
    );
    assert!(platform::alive(&server.identity));
    admitted.write_all(b"F").unwrap();
}

fn control(harness: &Harness, operation: &str) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    assert!(matches!(
        runtime
            .block_on(coordinator::control(&harness.paths, operation, None))
            .unwrap(),
        Event::Ack
    ));
}

#[test]
#[ignore = "requires BAZELQUEUE_TEST_BAZEL; real concurrent native actions"]
fn native_distinct_workspaces_execute_in_parallel_and_each_may_use_every_cpu() {
    let mut harness = Harness::new(2);
    native_workspace(&harness, "");
    let mut config = Config::load(&harness.paths).unwrap();
    config.cpu_capacity = 7;
    config.save(&harness.paths).unwrap();
    control(&harness, "drain");
    let mut listeners = Vec::new();
    for label in ["one", "two"] {
        let workspace = harness.root.path().join(label);
        fs::create_dir(&workspace).unwrap();
        for file in ["MODULE.bazel", "MODULE.bazel.lock"] {
            fs::copy(
                harness.root.path().join("workspace").join(file),
                workspace.join(file),
            )
            .unwrap();
        }
        fs::copy(
            harness.root.path().join("workspace/.bazelversion"),
            workspace.join(".bazelversion"),
        )
        .unwrap();
        let socket = harness.sockets.path().join(format!("{label}.sock"));
        listeners.push(UnixListener::bind(&socket).unwrap());
        fs::write(workspace.join("BUILD.bazel"), format!("genrule(name=\"held\",outs=[\"held.txt\"],tags=[\"local\"],cmd=\"{} hold {}; echo done > $@\")\n", env!("CARGO_BIN_EXE_fixture-backend"), socket.display())).unwrap();
        let mut args = native_args(&harness, "build");
        args.push("//:held".into());
        let child = native_command(&harness, args)
            .current_dir(workspace)
            .stdout(Stdio::null())
            .stderr(Stdio::from(
                fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(harness.root.path().join("native-output.log"))
                    .unwrap(),
            ))
            .spawn()
            .unwrap();
        harness.children.push(child);
    }
    harness.wait(|s| s.jobs.iter().filter(|job| job.state == "queued").count() == 2);
    control(&harness, "resume");
    let mut first = Harness::accepted(&listeners[0]);
    let mut second = Harness::accepted(&listeners[1]);
    let snapshot =
        harness.wait(|s| s.jobs.iter().filter(|job| job.state == "running").count() == 2);
    assert!(
        snapshot
            .jobs
            .iter()
            .filter(|job| job.state == "running")
            .all(|job| !job.request.budget.exclusive && job.request.budget.cpu == 7)
    );
    first.write_all(b"F").unwrap();
    second.write_all(b"F").unwrap();
    for child in &mut harness.children {
        assert!(child.wait().unwrap().success());
    }
}

#[test]
#[ignore = "requires BAZELQUEUE_TEST_BAZEL; a hooked native build beside a running one"]
fn native_build_with_hooks_runs_beside_another_build() {
    let mut harness = Harness::new(2);
    native_workspace(&harness, "");
    let mut config = Config::load(&harness.paths).unwrap();
    config.hooks.push(bazelqueue::config::Hook {
        program: env!("CARGO_BIN_EXE_fixture-backend").into(),
        arguments: vec!["exit".into(), "0".into()],
    });
    config.save(&harness.paths).unwrap();
    let busy = harness.spawn_hold("busy");
    let mut held = Harness::accepted(&busy);
    let workspace = harness.root.path().join("workspace");
    let socket = harness.sockets.path().join("native.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    fs::write(
        workspace.join("BUILD.bazel"),
        format!(
            "genrule(name=\"held\",outs=[\"held.txt\"],tags=[\"local\"],cmd=\"{} hold {}; echo done > $@\")\n",
            env!("CARGO_BIN_EXE_fixture-backend"),
            socket.display()
        ),
    )
    .unwrap();
    let mut args = native_args(&harness, "build");
    args.push("//:held".into());
    let child = native_command(&harness, args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    harness.children.push(child);
    let mut build = Harness::accepted(&listener);
    let snapshot =
        harness.wait(|s| s.jobs.iter().filter(|job| job.state == "running").count() == 2);
    assert!(
        snapshot
            .jobs
            .iter()
            .any(|job| job.request.command == "build" && !job.request.budget.exclusive)
    );
    build.write_all(b"F").unwrap();
    held.write_all(b"F").unwrap();
    for child in &mut harness.children {
        assert!(child.wait().unwrap().success());
    }
}

#[test]
fn preparing_hook_is_owned_after_guardian_loss_and_cancels_on_frontend_loss() {
    for guardian_loss in [true, false] {
        let mut harness = Harness::new(1);
        let socket = harness.sockets.path().join("hook.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let mut config = Config::load(&harness.paths).unwrap();
        config.hooks.push(bazelqueue::config::Hook {
            program: env!("CARGO_BIN_EXE_fixture-backend").into(),
            arguments: vec!["hold".into(), socket.to_string_lossy().into_owned()],
        });
        config.save(&harness.paths).unwrap();
        let shim = harness.root.path().join("bazelisk");
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_bazelqueue"), &shim).unwrap();
        let child = Command::new(shim)
            .arg("build")
            .env("BAZELQUEUE_HOME", &harness.paths.root)
            .env("BAZELQUEUE_SOCKET", &harness.paths.socket)
            .env("HOME", harness.root.path())
            .current_dir(harness.root.path())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        harness.children.push(child);
        let mut hook = Harness::accepted(&listener);
        let snapshot = harness.wait(|s| {
            s.jobs
                .iter()
                .any(|job| job.state == "preparing" && job.child.is_some())
        });
        let job = snapshot
            .jobs
            .iter()
            .find(|job| job.state == "preparing")
            .unwrap();
        let hook_identity = job.child.clone().unwrap();
        config.hooks.clear();
        config.save(&harness.paths).unwrap();
        if guardian_loss {
            platform::signal_pid(job.request.owner.pid, libc::SIGKILL);
            harness.wait(|s| s.jobs.iter().any(|job| job.state == "quarantined"));
            let next = harness.spawn_hold("next");
            harness.wait(|s| s.jobs.iter().any(|job| job.state == "queued"));
            assert!(next.accept().is_err());
            hook.write_all(b"F").unwrap();
            let mut admitted = Harness::accepted(&next);
            admitted.write_all(b"F").unwrap();
        } else {
            harness.children[0].kill().unwrap();
            harness.children[0].wait().unwrap();
            harness.wait(|s| s.jobs.iter().any(|job| job.terminal()));
            assert!(!platform::alive(&hook_identity));
        }
    }
}

#[test]
#[ignore = "requires BAZELQUEUE_TEST_BAZEL; released run memory leaves room for a build"]
fn native_run_releases_build_capacity_while_target_remains_alive() {
    let mut harness = Harness::new(1);
    let socket = harness.sockets.path().join("target.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    native_workspace(
        &harness,
        &format!(
            r#"genrule(name="runner",outs=["runner.sh"],executable=True,cmd="echo '#!/bin/sh' > $@; echo 'exec {} hold {}' >> $@; chmod +x $@")"#,
            env!("CARGO_BIN_EXE_fixture-backend"),
            socket.display()
        ),
    );
    let mut args = native_args(&harness, "run");
    args.push("//:runner".into());
    let child = native_command(&harness, args)
        .stdout(Stdio::null())
        .stderr(Stdio::from(
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(harness.root.path().join("native-output.log"))
                .unwrap(),
        ))
        .spawn()
        .unwrap();
    harness.children.push(child);
    let mut target = Harness::accepted(&listener);
    harness.wait(|s| s.jobs.iter().any(|job| job.state == "run_phase"));
    control(&harness, "drain");
    for _ in 0..2 {
        let mut args = native_args(&harness, "build");
        args.push("//:hello".into());
        let child = native_command(&harness, args)
            .stdout(Stdio::null())
            .stderr(Stdio::from(
                fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(harness.root.path().join("native-output.log"))
                    .unwrap(),
            ))
            .spawn()
            .unwrap();
        harness.children.push(child);
    }
    harness.wait(|s| s.jobs.iter().filter(|job| job.state == "queued").count() == 2);
    control(&harness, "resume");
    let snapshot = harness.wait(|s| {
        s.jobs
            .iter()
            .filter(|job| job.state == "finished" && job.request.command == "build")
            .count()
            == 2
    });
    assert!(snapshot.jobs.iter().any(|job| job.state == "run_phase"));
    assert!(harness.children[1].wait().unwrap().success());
    assert!(harness.children[2].wait().unwrap().success());
    target.write_all(b"F").unwrap();
    assert!(harness.children[0].wait().unwrap().success());
}

#[test]
fn run_footprint_includes_owned_foreground_descendants() {
    let sockets = common::sockets();
    let socket = sockets.path().join("memory.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_fixture-backend"))
        .arg("tree-hold")
        .arg(socket)
        .spawn()
        .unwrap();
    let mut held = Harness::accepted(&listener);
    let identity = platform::identity(child.id()).unwrap();
    let memory = platform::process_memory(&[identity]);
    held.write_all(b"F").unwrap();
    assert!(child.wait().unwrap().success());
    assert!(
        memory >= 128,
        "descendant allocation was omitted: {memory} MiB"
    );
}

/// What a server's tree is charged for, not what happens to be resident: a
/// clean file mapping is resident but reclaimable, and memory macOS compressed
/// or swapped out under pressure is charged but no longer resident.
#[test]
fn run_footprint_counts_charged_memory_of_server_descendants_not_mapped_files() {
    let root = common::scratch("bqf-");
    let mapped = root.path().join("mapped");
    fs::write(&mapped, vec![1_u8; 512 * 1024 * 1024]).unwrap();
    let sockets = common::sockets();
    let socket = sockets.path().join("memory.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut server = Command::new(env!("CARGO_BIN_EXE_fixture-backend"))
        .arg("mapped-tree-hold")
        .arg(&socket)
        .arg(&mapped)
        .spawn()
        .unwrap();
    let mut held = Harness::accepted(&listener);
    let identity = platform::identity(server.id()).unwrap();
    let memory = platform::process_memory(&[identity]);
    held.write_all(b"F").unwrap();
    assert!(server.wait().unwrap().success());
    assert!(
        (128..384).contains(&memory),
        "expected the 128 MiB a grandchild wrote, without the 512 MiB file mapping: {memory} MiB"
    );
}

#[test]
fn the_state_of_an_older_version_loads_and_a_shell_running_its_shim_holds_nothing() {
    let mut harness = Harness::seeded(1, None, |state| {
        fs::write(
            state.join("config.toml"),
            format!(
                "backend = {:?}\ncpu_capacity = 8\nmemory_capacity_mib = 4096\nmax_builds = 1\npressure_recovery_samples = 3\nlegacy = []\n",
                env!("CARGO_BIN_EXE_fixture-backend")
            ),
        )
        .unwrap();
        let database = rusqlite::Connection::open(state.join("queue.sqlite3")).unwrap();
        database
            .execute_batch(
                "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL); PRAGMA user_version=1;",
            )
            .unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let hour = now / 3_600_000 * 3_600_000;
        for (key, value) in [
            (
                "legacy_shims",
                serde_json::json!([state.parent().unwrap().join("bazelisk")]),
            ),
            (
                "utilization",
                serde_json::json!({"hours": [{
                    "start_unix_ms": hour, "observed_ms": 1000, "busy_ms": 0,
                    "reserved_cpu_percent_ms": 0.0, "reserved_memory_percent_ms": 0.0,
                    "host_cpu_percent_ms": 0.0, "host_cpu_observed_ms": 0,
                    "waited_ms": {"legacy_draining": 5000}
                }]}),
            ),
        ] {
            database
                .execute(
                    "INSERT INTO settings(key,value) VALUES(?1,?2)",
                    [key, &value.to_string()],
                )
                .unwrap();
        }
    });
    let waited: u64 = harness
        .snapshot()
        .unwrap()
        .utilization
        .iter()
        .flat_map(|hour| hour.waited_ms.values())
        .sum();
    assert_eq!(waited, 5000);

    let socket = harness.sockets.path().join("shim.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let shim = harness.root.path().join("bazelisk");
    fs::write(
        &shim,
        format!(
            "{} hold {}; result=$?; exit $result\n",
            env!("CARGO_BIN_EXE_fixture-backend"),
            socket.display()
        ),
    )
    .unwrap();
    let mut shell = Command::new("/bin/bash").arg(&shim).spawn().unwrap();
    let mut held = Harness::accepted(&listener);
    let build = harness.spawn_hold("build");
    let mut admitted = Harness::accepted(&build);
    assert!(shell.try_wait().unwrap().is_none());
    admitted.write_all(b"F").unwrap();
    assert!(harness.children[0].wait().unwrap().success());
    held.write_all(b"F").unwrap();
    assert!(shell.wait().unwrap().success());
}

#[test]
fn draining_holds_a_checked_build_in_the_queue_instead_of_failing_it() {
    let mut harness = Harness::new(1);
    fs::write(
        harness.paths.root.join("resources.json"),
        r#"{"pressure":1,"total_mib":65536,"available_mib":32768,"swap_in_bytes":0,"swap_out_bytes":0,"swap_used_mib":0,"disk_free_mib":1048576}"#,
    )
    .unwrap();
    let workspace = emulated_workspace(&harness, "held");
    fs::write(workspace.join("check"), "0").unwrap();
    finished_ok(&mut emulated_bazel(&harness, "held", &["build", "//:x"]));
    let socket = |name: &str| {
        let listener = UnixListener::bind(harness.sockets.path().join(name)).unwrap();
        listener.set_nonblocking(true).unwrap();
        fs::write(
            workspace.join(name.trim_end_matches(".sock")),
            listener
                .local_addr()
                .unwrap()
                .as_pathname()
                .unwrap()
                .as_os_str()
                .as_encoded_bytes(),
        )
        .unwrap();
        listener
    };
    let checker = socket("check_hold.sock");
    let holder = socket("hold.sock");
    let build = emulated_bazel(&harness, "held", &["build", "//:x"])
        .spawn()
        .unwrap();
    harness.children.push(build);
    let mut checking = Harness::accepted(&checker);
    control(&harness, "drain");
    checking.write_all(b"F").unwrap();

    let deadline = Instant::now() + START_DEADLINE;
    let snapshot = loop {
        if let Some(status) = harness.children[0].try_wait().unwrap() {
            let mut stderr = String::new();
            harness.children[0]
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut stderr)
                .unwrap();
            panic!("the build ended before admission ({status}): {stderr}");
        }
        if let Some(snapshot) = harness.snapshot()
            && snapshot.jobs.iter().any(|job| {
                job.state == "queued"
                    && job.request.prepared
                    && job.fast == bazelqueue::protocol::FastLane::Declined
            })
        {
            break snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "the build never reached the queue"
        );
        std::thread::yield_now();
    };
    assert_not_started(&holder);
    let id = snapshot
        .jobs
        .iter()
        .find(|job| job.state == "queued")
        .unwrap()
        .request
        .id
        .clone();
    let mut waiter = harness
        .command()
        .args(["wait", &id])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    assert!(
        harness
            .snapshot()
            .unwrap()
            .jobs
            .iter()
            .any(|job| job.request.id == id && job.state == "queued")
    );
    assert!(waiter.try_wait().unwrap().is_none());
    control(&harness, "resume");
    let mut admitted = Harness::accepted(&holder);
    admitted.write_all(b"F").unwrap();
    assert!(harness.children[0].wait().unwrap().success());
    assert!(waiter.wait().unwrap().success());
    assert_eq!(emulated_log(&workspace), ["run", "check", "run"]);
}

#[test]
fn invalid_resume_retains_coordinator_ownership_and_drained_state() {
    let mut harness = Harness::new(1);
    control(&harness, "drain");
    let successor = harness.spawn_hold("successor");
    let before = harness.wait(|s| s.jobs.iter().any(|job| job.state == "queued"));
    let original = fs::read(&harness.paths.config).unwrap();
    fs::write(&harness.paths.config, "cpu_capacity=0\n").unwrap();
    let output = harness.command().arg("resume").output().unwrap();
    assert!(!output.status.success());
    let after = harness
        .snapshot()
        .expect("invalid resume killed coordinator");
    assert_eq!(after.daemon, before.daemon);
    assert!(after.drained);
    assert!(successor.accept().is_err());
    fs::write(&harness.paths.config, original).unwrap();
    control(&harness, "resume");
    let mut admitted = Harness::accepted(&successor);
    admitted.write_all(b"F").unwrap();
    assert!(harness.children[0].wait().unwrap().success());
}

#[test]
fn explicit_execution_keeps_helper_image_after_original_binary_is_removed() {
    let mut harness = Harness::new(1);
    let origin = harness.root.path().join("bazelqueue");
    fs::copy(env!("CARGO_BIN_EXE_bazelqueue"), &origin).unwrap();
    let socket = harness.sockets.path().join("owned.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let child = Command::new(&origin)
        .args(["exec", "--", env!("CARGO_BIN_EXE_fixture-backend"), "hold"])
        .arg(socket)
        .env("BAZELQUEUE_HOME", &harness.paths.root)
        .env("BAZELQUEUE_SOCKET", &harness.paths.socket)
        .env("HOME", harness.root.path())
        .current_dir(harness.root.path())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    harness.children.push(child);
    let mut held = Harness::accepted(&listener);
    let before = harness.wait(|s| s.jobs.iter().any(|job| job.state == "running"));
    let owner = before.jobs[0].request.owner.clone();
    fs::remove_file(origin).unwrap();
    harness.daemon.kill().unwrap();
    harness.daemon.wait().unwrap();
    let after = harness.wait(|s| s.jobs.iter().any(|job| job.state == "running"));
    assert_eq!(after.jobs[0].request.owner, owner);
    assert_eq!(after.jobs[0].child, before.jobs[0].child);
    held.write_all(b"F").unwrap();
    assert!(harness.children[0].wait().unwrap().success());
}

#[test]
#[ignore = "requires BAZELQUEUE_TEST_BAZEL; helper retention during native run handoff"]
fn native_run_handoff_survives_original_binary_removal_and_restart() {
    let mut harness = Harness::new(1);
    let socket = harness.sockets.path().join("build.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    native_workspace(
        &harness,
        &format!(
            r#"genrule(name="runner",outs=["runner.sh"],executable=True,tags=["local"],cmd="{} hold {}; echo '#!/bin/sh' > $@; echo 'printf retained-target' >> $@; chmod +x $@")"#,
            env!("CARGO_BIN_EXE_fixture-backend"),
            socket.display()
        ),
    );
    let origin = harness.root.path().join("bazelisk");
    fs::copy(env!("CARGO_BIN_EXE_bazelqueue"), &origin).unwrap();
    let mut args = native_args(&harness, "run");
    args.push("//:runner".into());
    let child = Command::new(&origin)
        .args(args)
        .env("BAZELQUEUE_HOME", &harness.paths.root)
        .env("BAZELQUEUE_SOCKET", &harness.paths.socket)
        .env("HOME", harness.root.path())
        .current_dir(harness.root.path().join("workspace"))
        .stdout(Stdio::piped())
        .stderr(Stdio::from(
            fs::File::create(harness.root.path().join("native-output.log")).unwrap(),
        ))
        .spawn()
        .unwrap();
    harness.children.push(child);
    let mut build = Harness::accepted(&listener);
    let before = harness.wait(|s| s.jobs.iter().any(|job| job.state == "running"));
    fs::remove_file(origin).unwrap();
    harness.daemon.kill().unwrap();
    harness.daemon.wait().unwrap();
    let after = harness.wait(|s| s.jobs.iter().any(|job| job.state == "running"));
    assert_eq!(after.jobs[0].request.owner, before.jobs[0].request.owner);
    assert_eq!(after.jobs[0].child, before.jobs[0].child);
    build.write_all(b"F").unwrap();
    assert!(harness.children[0].wait().unwrap().success());
    let mut output = Vec::new();
    harness.children[0]
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut output)
        .unwrap();
    assert_eq!(output, b"retained-target");
}

#[test]
fn interrupt_sent_to_frontend_is_forwarded_to_owned_backend() {
    use std::os::unix::process::ExitStatusExt;
    let mut harness = Harness::new(1);
    let listener = harness.spawn_hold("interrupted");
    let _held = Harness::accepted(&listener);
    platform::signal_pid(harness.children[0].id(), libc::SIGINT);
    harness.wait(|s| s.jobs.iter().any(|job| job.terminal()));
    assert_eq!(
        harness.children[0].wait().unwrap().signal(),
        Some(libc::SIGINT)
    );
}

fn shim(harness: &Harness) -> Command {
    let shim = harness.root.path().join("bazelisk");
    if !shim.exists() {
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_bazelqueue"), &shim).unwrap();
    }
    let mut command = Command::new(shim);
    command
        .env("BAZELQUEUE_HOME", &harness.paths.root)
        .env("BAZELQUEUE_SOCKET", &harness.paths.socket)
        .env("HOME", harness.root.path())
        .current_dir(harness.root.path())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command
}
fn exits(child: &mut Child) -> std::process::ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "command kept waiting in the queue"
        );
        std::thread::yield_now();
    }
}
fn stderr_lines(child: &mut Child) -> std::sync::mpsc::Receiver<String> {
    use std::io::BufRead;
    let (sender, lines) = std::sync::mpsc::channel();
    let stderr = std::io::BufReader::new(child.stderr.take().unwrap());
    std::thread::spawn(move || {
        for line in stderr.lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    lines
}
fn wait_for_line(lines: &std::sync::mpsc::Receiver<String>, text: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match lines.recv_timeout(left) {
            Ok(line) if line.contains(text) => return,
            Ok(_) => {}
            Err(_) => panic!("never printed {text:?}"),
        }
    }
}

#[test]
fn read_only_commands_return_while_an_exclusive_job_runs() {
    let mut harness = Harness::new(1);
    let busy = harness.spawn_hold("busy");
    let mut held = Harness::accepted(&busy);
    for args in [
        vec!["info", "execution_root"],
        vec!["cquery", "//:x"],
        vec!["--version"],
    ] {
        let mut child = shim(&harness).args(&args).spawn().unwrap();
        assert_eq!(exits(&mut child).code(), Some(2), "{args:?}");
    }
    held.write_all(b"F").unwrap();
}

#[test]
fn clean_expunge_waits_only_for_its_own_workspace() {
    let mut harness = Harness::new(1);
    let busy = harness.spawn_hold("busy");
    let mut held = Harness::accepted(&busy);
    let other = harness.root.path().join("other");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("WORKSPACE.bazel"), "").unwrap();
    let mut elsewhere = shim(&harness)
        .args(["clean", "--expunge"])
        .current_dir(&other)
        .spawn()
        .unwrap();
    assert_eq!(exits(&mut elsewhere).code(), Some(2));
    let mut same = shim(&harness)
        .args(["clean", "--expunge"])
        .current_dir(harness.root.path().join("busy"))
        .spawn()
        .unwrap();
    let lines = stderr_lines(&mut same);
    wait_for_line(&lines, "waiting: workspace is busy");
    assert!(same.try_wait().unwrap().is_none());
    held.write_all(b"F").unwrap();
    assert_eq!(exits(&mut same).code(), Some(2));
}

#[test]
fn preflight_hooks_run_one_at_a_time_inside_their_own_reservations() {
    let mut harness = Harness::new(2);
    let socket = harness.sockets.path().join("hook.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut config = Config::load(&harness.paths).unwrap();
    config.hooks.push(bazelqueue::config::Hook {
        program: env!("CARGO_BIN_EXE_fixture-backend").into(),
        arguments: vec!["hold".into(), socket.to_string_lossy().into_owned()],
    });
    config.save(&harness.paths).unwrap();
    let (sender, lines) = std::sync::mpsc::channel();
    for label in ["one", "two"] {
        let lane = harness.root.path().join(label);
        fs::create_dir(&lane).unwrap();
        fs::write(lane.join("WORKSPACE.bazel"), "").unwrap();
        let mut child = harness
            .command()
            .args([
                "exec",
                "--",
                env!("CARGO_BIN_EXE_fixture-backend"),
                "exit",
                "0",
            ])
            .current_dir(lane)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = stderr_lines(&mut child);
        let sender = sender.clone();
        std::thread::spawn(move || {
            for line in output {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        harness.children.push(child);
    }
    let mut first = Harness::accepted(&listener);
    wait_for_line(&lines, "waiting for another invocation's preflight hooks");
    let snapshot = harness.snapshot().unwrap();
    assert_eq!(
        snapshot
            .jobs
            .iter()
            .filter(|job| job.holds_capacity())
            .count(),
        2
    );
    first.write_all(b"F").unwrap();
    let mut second = Harness::accepted(&listener);
    second.write_all(b"F").unwrap();
    for child in &mut harness.children {
        assert!(exits(child).success());
    }
}

#[test]
fn an_agent_learns_a_queued_result_from_one_backgrounded_call() {
    let mut harness = Harness::new(1);
    let first = harness.spawn_hold("a");
    let mut a = Harness::accepted(&first);
    let ahead = harness.spawn_hold("c");
    harness.wait(|s| s.jobs.iter().any(|job| job.state == "queued"));
    let lane = harness.root.path().join("b");
    fs::create_dir_all(&lane).unwrap();
    fs::write(lane.join("WORKSPACE.bazel"), "").unwrap();
    let socket = harness.sockets.path().join("b.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let copy = harness.root.path().join("result.json");
    let agent = harness
        .command()
        .args(["exec", "--", env!("CARGO_BIN_EXE_fixture-backend"), "hold"])
        .arg(&socket)
        .arg("3")
        .env("BAZELQUEUE_SUMMARY", &copy)
        .env_remove("BAZELQUEUE_PROGRESS")
        .current_dir(&lane)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    harness.children.push(agent);
    let lane_name = lane.canonicalize().unwrap().to_string_lossy().into_owned();
    let snapshot = harness.wait(|s| {
        s.jobs
            .iter()
            .any(|job| job.request.workspace == lane_name && job.state == "queued")
    });
    let id = snapshot
        .jobs
        .iter()
        .find(|job| job.request.workspace == lane_name)
        .unwrap()
        .request
        .id
        .clone();
    let waiter = |command: &mut Command| {
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let by_id = waiter(harness.command().args(["wait", &id]));
    let by_workspace = waiter(harness.command().arg("wait").current_dir(&lane));
    harness.children.push(by_id);
    harness.children.push(by_workspace);
    a.write_all(b"F").unwrap();
    let mut c = Harness::accepted(&ahead);
    harness.wait(|s| {
        s.jobs
            .iter()
            .any(|job| job.request.id == id && job.state == "queued")
    });
    c.write_all(b"F").unwrap();
    let mut b = Harness::accepted(&listener);
    for waiter in &mut harness.children[3..] {
        assert!(
            waiter.try_wait().unwrap().is_none(),
            "wait returned before the run ended"
        );
    }
    b.write_all(b"F").unwrap();
    let mut outputs = Vec::new();
    for child in &mut harness.children[2..] {
        let status = child.wait().unwrap();
        let mut output = String::new();
        child
            .stdout
            .take()
            .map(|mut out| out.read_to_string(&mut output).unwrap());
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut output)
            .unwrap();
        outputs.push((status.code(), output));
    }
    let (agent_code, agent_output) = &outputs[0];
    assert_eq!(*agent_code, Some(3));
    let lines: Vec<_> = agent_output.lines().collect();
    assert_eq!(lines.len(), 5, "{agent_output}");
    assert!(
        lines[0].starts_with(&format!("bazelqueue: queued {id} at position 2 (waiting: ")),
        "{agent_output}"
    );
    assert!(
        lines[1].starts_with("bazelqueue: this call exits when the build ends"),
        "{agent_output}"
    );
    assert!(lines[2].starts_with(&format!("bazelqueue: started {id} after ")));
    assert!(
        lines[3].starts_with(&format!("bazelqueue: finished {id} exit=3 queued="))
            && lines[3].ends_with(" failed=unreported"),
        "{agent_output}"
    );
    let summary_path = harness.paths.root.join("runs").join(format!("{id}.json"));
    assert_eq!(
        lines[4],
        format!("bazelqueue: summary {}", summary_path.display())
    );
    for (code, output) in &outputs[1..] {
        assert_eq!(*code, Some(3), "{output}");
        assert_eq!(output.lines().collect::<Vec<_>>(), lines[3..], "{output}");
    }
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&copy).unwrap()).unwrap();
    assert_eq!(saved["id"], id.as_str());
    assert_eq!(saved["exit_code"], 3);
    assert_eq!(fs::read(&copy).unwrap(), fs::read(&summary_path).unwrap());
}

const RUNNING_OUT: u32 = 4;
const WITH_ROOM: u32 = 1;

/// A Mac whose memory readings the test writes, up to four virtual seconds apart.
struct Memory {
    second: u64,
}
impl Memory {
    fn new(harness: &mut Harness) -> Self {
        let mut memory = Self { second: 100 };
        memory.read(harness, WITH_ROOM, 8);
        memory
    }
    /// Waits until the coordinator has judged each reading, so none is skipped.
    fn read(&mut self, harness: &mut Harness, pressure: u32, seconds: u64) -> Snapshot {
        let mut last = None;
        let end = self.second + seconds;
        while self.second < end {
            self.second = end.min(self.second + 4);
            let at_ms = self.second * 1000;
            let sample = serde_json::json!({"at_ms":at_ms,"pressure":pressure,"total_mib":18432,"available_mib":12000,"swap_in_bytes":0,"swap_out_bytes":0,"swap_used_mib":4096,"disk_free_mib":1048576});
            platform::atomic_write(
                &harness.paths.root.join("resources.json"),
                &serde_json::to_vec(&sample).unwrap(),
            )
            .unwrap();
            last = Some(harness.wait(|s| {
                s.resources
                    .as_ref()
                    .is_some_and(|resources| resources.sample.at_ms == at_ms)
            }));
        }
        last.unwrap()
    }
}

/// An emulated build that runs until its stream is written to.
struct Held {
    client: Child,
    state: PathBuf,
    listener: UnixListener,
    events: PathBuf,
}
fn held(harness: &Harness, name: &str) -> Held {
    let state = emulated_workspace(harness, name);
    let socket = harness.sockets.path().join(format!("{name}.sock"));
    let listener = UnixListener::bind(&socket).unwrap();
    fs::write(state.join("hold"), socket.to_str().unwrap()).unwrap();
    let events = harness.root.path().join(format!("{name}.events.json"));
    let flag = format!("--build_event_json_file={}", events.display());
    let client = emulated_bazel(harness, name, &["test", "//:x", &flag])
        .spawn()
        .unwrap();
    Held {
        client,
        state,
        listener,
        events,
    }
}
fn job<'a>(snapshot: &'a Snapshot, name: &str) -> &'a bazelqueue::protocol::Job {
    snapshot
        .jobs
        .iter()
        .find(|job| job.request.workspace.ends_with(&format!("/{name}")))
        .unwrap()
}
fn runs(build: &Held) -> usize {
    emulated_log(&build.state)
        .iter()
        .filter(|line| *line == "run")
        .count()
}
/// Two builds side by side; the second one entered last.
fn two_running(harness: &mut Harness) -> (Held, UnixStream, Held, UnixStream) {
    let older = held(harness, "older");
    let first = Harness::accepted(&older.listener);
    let newest = held(harness, "newest");
    let second = Harness::accepted(&newest.listener);
    harness.wait(|s| job(s, "newest").state == "running");
    (older, first, newest, second)
}
/// Makes a build outlive the interrupt until its stream is written to.
fn survives_interrupt(harness: &Harness, name: &str) {
    fs::write(
        emulated_workspace(harness, name).join("ignore_interrupt"),
        "",
    )
    .unwrap();
}

#[test]
fn when_memory_runs_out_the_newest_build_goes_back_and_its_caller_still_gets_exit_zero() {
    let mut harness = Harness::new(2);
    let mut memory = Memory::new(&mut harness);
    let (older, mut first, newest, _stopped) = two_running(&mut harness);
    memory.read(&mut harness, RUNNING_OUT, 4);
    let later = held(&harness, "later");
    harness.wait(|s| {
        s.jobs
            .iter()
            .any(|job| job.request.workspace.ends_with("/later") && job.state == "queued")
    });
    assert!(fs::metadata(&newest.events).unwrap().len() > 0);

    memory.read(&mut harness, RUNNING_OUT, 15);
    let waiting = harness.wait(|s| job(s, "newest").state == "queued");
    let SentBack::Done(shortage) = job(&waiting, "newest").sent_back else {
        panic!("{:?}", job(&waiting, "newest"));
    };
    assert_eq!(shortage.cause, Cause::Memory);
    assert_eq!(job(&waiting, "older").state, "running");
    assert!(job(&waiting, "older").sent_back.is_never());
    assert_eq!(job(&waiting, "newest").child, None);
    assert!(
        job(&waiting, "newest")
            .request
            .budget
            .estimate
            .is_some_and(|had| had.measured_memory && had.memory_mib > 0)
    );
    assert_eq!(fs::metadata(&newest.events).unwrap().len(), 0);
    let waiting = harness.wait(|s| {
        [("newest", 1), ("later", 2)].iter().all(|(name, place)| {
            job(s, name)
                .wait
                .as_ref()
                .is_some_and(|wait| wait.position == *place)
        })
    });
    assert_eq!(
        bazelqueue::utilization::Day::of(&waiting.utilization).sent_back,
        1
    );
    let status = harness.command().arg("status").output().unwrap();
    assert!(
        String::from_utf8_lossy(&status.stdout).contains("sent back to the queue once"),
        "{status:?}"
    );

    first.write_all(b"F").unwrap();
    assert!(finished(older.client).status.success());
    memory.read(&mut harness, WITH_ROOM, 8);
    let mut again = Harness::accepted(&newest.listener);
    let mut last = Harness::accepted(&later.listener);
    let started = harness.snapshot().unwrap();
    assert!(job(&started, "newest").started_at_ms <= job(&started, "later").started_at_ms);
    assert!(fs::metadata(&newest.events).unwrap().len() > 0);
    again.write_all(b"F").unwrap();
    last.write_all(b"F").unwrap();
    assert!(finished(later.client).status.success());

    assert_eq!(runs(&newest), 2);
    let output = finished(newest.client);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    let steps = [
        "bazelqueue: started ",
        "back to the queue: the Mac ran out of memory",
        "bazelqueue: queued ",
        "bazelqueue: started ",
        "bazelqueue: finished ",
    ];
    let mut lines = stderr.lines();
    for step in steps {
        assert!(
            lines.any(|line| line.contains(step)),
            "missing {step}: {stderr}"
        );
    }
    assert!(
        stderr.contains(" exit=0") && stderr.contains(" sent_back=1 (out of memory) discarded="),
        "{stderr}"
    );
}

#[test]
fn a_spike_of_critical_pressure_and_a_lone_build_stop_nothing() {
    let mut harness = Harness::new(2);
    let mut memory = Memory::new(&mut harness);
    let (older, mut first, newest, mut second) = two_running(&mut harness);
    memory.read(&mut harness, RUNNING_OUT, 12);
    memory.read(&mut harness, 2, 20);
    memory.read(&mut harness, RUNNING_OUT, 12);
    second.write_all(b"F").unwrap();
    assert!(finished(newest.client).status.success());
    harness.wait(|s| job(s, "newest").terminal());
    let alone = memory.read(&mut harness, RUNNING_OUT, 40);
    assert_eq!(job(&alone, "older").state, "running");
    assert!(alone.jobs.iter().all(|job| job.sent_back.is_never()));
    first.write_all(b"F").unwrap();
    assert!(finished(older.client).status.success());
}

#[test]
fn a_build_still_stopping_keeps_its_reservation_and_a_cancel_ends_it_there() {
    let mut harness = Harness::new(2);
    let mut memory = Memory::new(&mut harness);
    survives_interrupt(&harness, "newest");
    let (older, mut first, newest, mut second) = two_running(&mut harness);
    memory.read(&mut harness, RUNNING_OUT, 15);
    harness.wait(|s| matches!(job(s, "newest").sent_back, SentBack::Stopping(_)));
    let stopping = memory.read(&mut harness, RUNNING_OUT, 16);
    if matches!(job(&stopping, "newest").sent_back, SentBack::Stopping(_)) {
        assert!(job(&stopping, "newest").holds_build_capacity());
        assert!(
            job(&stopping, "older").sent_back.is_never(),
            "a second build was stopped before the first had"
        );
    }
    let id = job(&stopping, "newest").request.id.clone();
    assert!(
        harness
            .command()
            .args(["cancel", &id])
            .status()
            .unwrap()
            .success()
    );
    let _ = second.write_all(b"I");
    let done = harness.wait(|s| job(s, "newest").terminal());
    assert!(
        matches!(job(&done, "newest").code, Some(8 | 130 | 137)),
        "{:?}",
        job(&done, "newest")
    );
    assert_eq!(runs(&newest), 1);
    assert!(!finished(newest.client).status.success());
    first.write_all(b"F").unwrap();
    assert!(finished(older.client).status.success());
}

#[test]
fn a_returned_build_cancelled_in_the_queue_never_runs_again() {
    let mut harness = Harness::new(2);
    let mut memory = Memory::new(&mut harness);
    let (older, mut first, newest, _stopped) = two_running(&mut harness);
    memory.read(&mut harness, RUNNING_OUT, 15);
    harness.wait(|s| job(s, "newest").state == "queued");
    platform::signal_pid(newest.client.id(), libc::SIGINT);
    harness.wait(|s| job(s, "newest").terminal());
    first.write_all(b"F").unwrap();
    assert!(finished(older.client).status.success());
    memory.read(&mut harness, WITH_ROOM, 8);
    assert_eq!(runs(&newest), 1);
    assert_eq!(finished(newest.client).status.signal(), Some(libc::SIGINT));
}

#[test]
fn a_guardian_that_dies_while_its_build_stops_leaves_the_reservation_until_it_has() {
    let mut harness = Harness::new(2);
    let mut memory = Memory::new(&mut harness);
    survives_interrupt(&harness, "newest");
    let (older, mut first, newest, mut second) = two_running(&mut harness);
    memory.read(&mut harness, RUNNING_OUT, 15);
    let stopping = harness.wait(|s| matches!(job(s, "newest").sent_back, SentBack::Stopping(_)));
    platform::signal_pid(job(&stopping, "newest").request.owner.pid, libc::SIGKILL);
    let orphan = harness.wait(|s| job(s, "newest").state == "quarantined");
    assert!(job(&orphan, "newest").holds_build_capacity());
    second.write_all(b"I").unwrap();
    let client = job(&orphan, "newest").child.clone().unwrap();
    until(|| !platform::alive(&client));
    // Its Bazel server is this test's own process, which recovery cannot verify.
    let unverified = memory.read(&mut harness, WITH_ROOM, 8);
    assert!(job(&unverified, "newest").holds_build_capacity());
    assert_eq!(runs(&newest), 1);
    first.write_all(b"F").unwrap();
    assert!(finished(older.client).status.success());
    assert!(!finished(newest.client).status.success());
}

#[test]
fn a_coordinator_restarted_while_a_build_stops_still_takes_it_back() {
    let mut harness = Harness::new(2);
    let mut memory = Memory::new(&mut harness);
    survives_interrupt(&harness, "newest");
    let (older, mut first, newest, mut second) = two_running(&mut harness);
    memory.read(&mut harness, RUNNING_OUT, 15);
    harness.wait(|s| matches!(job(s, "newest").sent_back, SentBack::Stopping(_)));
    harness.daemon.kill().unwrap();
    harness.daemon.wait().unwrap();
    second.write_all(b"I").unwrap();
    harness.wait(|s| {
        job(s, "newest").state == "queued"
            && matches!(job(s, "newest").sent_back, SentBack::Done(_))
    });
    first.write_all(b"F").unwrap();
    assert!(finished(older.client).status.success());
    memory.read(&mut harness, WITH_ROOM, 8);
    let mut again = Harness::accepted(&newest.listener);
    again.write_all(b"F").unwrap();
    assert_eq!(runs(&newest), 2);
    assert!(finished(newest.client).status.success());
}

#[test]
fn each_build_goes_back_once_however_long_the_shortage_lasts() {
    let mut harness = Harness::new(2);
    let mut memory = Memory::new(&mut harness);
    let (older, _first, newest, _second) = two_running(&mut harness);
    let mut again = Vec::new();
    for (name, build) in [("newest", &newest), ("older", &older)] {
        memory.read(&mut harness, RUNNING_OUT, 15);
        harness.wait(|s| matches!(job(s, name).sent_back, SentBack::Done(_)));
        memory.read(&mut harness, WITH_ROOM, 8);
        again.push(Harness::accepted(&build.listener));
        harness.wait(|s| job(s, name).state == "running");
    }
    let still = memory.read(&mut harness, RUNNING_OUT, 40);
    for name in ["older", "newest"] {
        assert_eq!(job(&still, name).state, "running");
        assert!(matches!(job(&still, name).sent_back, SentBack::Done(_)));
    }
    for stream in &mut again {
        stream.write_all(b"F").unwrap();
    }
    for build in [older, newest] {
        assert_eq!(runs(&build), 2);
        assert!(finished(build.client).status.success());
    }
}

/// What a program following an event file sees: how often it shrank, and each invocation
/// and end it read.
fn follow(events: &Path, done: &std::sync::atomic::AtomicBool) -> Vec<String> {
    let started = Instant::now();
    let mut seen = Vec::new();
    let mut offset = 0;
    loop {
        let last = done.load(std::sync::atomic::Ordering::SeqCst);
        let text = fs::read(events).unwrap_or_default();
        if text.len() < offset {
            seen.push(format!("shrank to {}", text.len()));
            eprintln!(
                "{:?} shrank from {offset} to {}",
                started.elapsed(),
                text.len()
            );
            offset = 0;
        }
        while let Some(length) = text[offset..].iter().position(|byte| *byte == b'\n') {
            let event: serde_json::Value =
                serde_json::from_slice(&text[offset..offset + length]).unwrap();
            offset += length + 1;
            if let Some(name) = event.pointer("/finished/exitCode/name") {
                seen.push(format!("finished {}", name.as_str().unwrap()));
            } else if event.get("started").is_some() {
                seen.push("started".into());
            }
            if event.get("started").is_some() || event.get("finished").is_some() {
                eprintln!("{:?} {}", started.elapsed(), seen.last().unwrap());
            }
        }
        if last {
            return seen;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
#[ignore = "requires BAZELQUEUE_TEST_BAZEL; real Bazel sent back to the queue and run again"]
fn native_test_sent_back_keeps_its_passed_tests_and_empties_its_event_file() {
    let mut harness = Harness::new(2);
    let mut memory = Memory::new(&mut harness);
    native_workspace(&harness, "");
    let mut listeners = Vec::new();
    for label in ["older", "newest"] {
        let workspace = harness.root.path().join(label);
        fs::create_dir(&workspace).unwrap();
        for file in ["MODULE.bazel", "MODULE.bazel.lock", ".bazelversion"] {
            fs::copy(
                harness.root.path().join("workspace").join(file),
                workspace.join(file),
            )
            .unwrap();
        }
        let socket = harness.sockets.path().join(format!("{label}.sock"));
        listeners.push(UnixListener::bind(&socket).unwrap());
        fs::write(
            workspace.join("script_test.bzl"),
            "def _impl(ctx):\n    out = ctx.actions.declare_file(ctx.label.name + \".sh\")\n    ctx.actions.write(out, \"#!/bin/sh\\n\" + ctx.attr.run, is_executable = True)\n    return [DefaultInfo(executable = out)]\n\nscript_test = rule(_impl, test = True, attrs = {\"run\": attr.string()})\n",
        )
        .unwrap();
        fs::write(
            workspace.join("BUILD.bazel"),
            format!(
                "load(\":script_test.bzl\", \"script_test\")\nscript_test(name=\"quick\", run=\"true\")\nscript_test(name=\"held\", tags=[\"local\"], run=\"exec {} hold {}\")\n",
                env!("CARGO_BIN_EXE_fixture-backend"),
                socket.display()
            ),
        )
        .unwrap();
    }
    let events = harness.root.path().join("events.json");
    let run = |harness: &Harness, label: &str| {
        let mut args = native_args(harness, "test");
        args.extend(["//:quick".into(), "//:held".into()]);
        if label == "newest" {
            args.push(format!("--build_event_json_file={}", events.display()).into());
        }
        native_command(harness, args)
            .current_dir(harness.root.path().join(label))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let older = run(&harness, "older");
    let mut first = Harness::accepted(&listeners[0]);
    let newest = run(&harness, "newest");
    let reader = {
        let (events, done) = (events.clone(), done.clone());
        std::thread::spawn(move || follow(&events, &done))
    };
    let _stopped = Harness::accepted(&listeners[1]);
    until(|| {
        fs::read_to_string(&events).is_ok_and(|text| {
            text.lines().any(|line| {
                line.contains("\"testResult\":{\"label\":\"//:quick\"") && line.contains("PASSED")
            })
        })
    });
    memory.read(&mut harness, RUNNING_OUT, 15);
    harness.wait(|s| job(s, "newest").state == "queued");
    assert_eq!(fs::metadata(&events).unwrap().len(), 0);
    first.write_all(b"F").unwrap();
    assert!(finished(older).status.success());
    memory.read(&mut harness, WITH_ROOM, 8);
    let mut again = Harness::accepted(&listeners[1]);
    again.write_all(b"F").unwrap();
    let output = finished(newest);
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_eq!(
        reader.join().unwrap(),
        [
            "started",
            "finished INTERRUPTED",
            "shrank to 0",
            "started",
            "finished SUCCESS"
        ],
        "{stderr}"
    );
    let end = harness.wait(|s| job(s, "newest").terminal());
    let summary = bazelqueue::summary::load(&harness.paths, &job(&end, "newest").request.id)
        .unwrap()
        .unwrap();
    assert_eq!((summary.tests_total, summary.tests_cached), (2, 1));
    assert_eq!(summary.sent_back, 1);
    eprintln!("{stderr}");
}
