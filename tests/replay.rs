//! Replays recorded runs through the real scheduler on virtual time, so a change
//! to admission is measured on what the queue actually received. The recorded
//! history stays outside the repository: point `BAZELQUEUE_REPLAY_RUNS` at a
//! `runs` directory and run the ignored test with `--nocapture`.
use bazelqueue::{
    brake::Brake,
    config::Config,
    estimate::Usage,
    platform::Identity,
    protocol::{Budget, FastLane, Job, NativeServer, Priority, Request},
    resources::{self, Sample},
    scheduler::{self, Capacity, Pressure},
};
use std::collections::HashMap;

const CHECK_SECONDS: f64 = 1.5;
const CACHED_SECONDS: f64 = 3.0;
const SERVER_MIB: u64 = 1200;
const WINDOW_SECONDS: f64 = 86_400.0;

#[derive(Clone)]
pub struct Run {
    pub registered: f64,
    pub ran: f64,
    pub workspace: String,
    pub key: String,
    pub test: bool,
}

#[derive(Clone, Copy)]
pub struct Scenario {
    /// What the Mac could give with none of these runs going.
    pub headroom_mib: u64,
    pub improved: bool,
}

pub struct Outcome {
    pub waits: Vec<f64>,
    pub cheap_waits: Vec<f64>,
}

fn config() -> Config {
    Config {
        cpu_capacity: 9,
        memory_capacity_mib: 11_264,
        fast_lane_slots: 2,
        action_memory_mib: Some(6144),
        worker_instances: 2,
        ..Config::default()
    }
}

fn identity(pid: u32) -> Identity {
    Identity {
        pid,
        birth: "replay".into(),
    }
}

fn request(run: &Run, sequence: u64, cheap: bool, predicted: bool) -> Request {
    let memory_mib = if cheap { 1800 } else { 2300 };
    Request {
        id: sequence.to_string(),
        owner: identity(1),
        lane: run.workspace.clone(),
        command: if run.test { "test" } else { "build" }.into(),
        budget: Budget {
            cpu: 9,
            memory_mib,
            exclusive: false,
            estimate: None,
        },
        prepared: false,
        workspace: run.workspace.clone(),
        fast_lane: run.test,
        predicted_cheap: predicted,
        priority: Priority::Normal,
    }
}

fn job(sequence: u64, request: Request, state: &str) -> Job {
    Job {
        sequence,
        request,
        state: state.into(),
        child: None,
        server: None,
        code: None,
        cancel: false,
        reason: None,
        retiring_server: None,
        fast: FastLane::Unchecked,
        passed: 0,
        progress: None,
        stall: None,
        sent_back: Default::default(),
        queued_at_ms: None,
        started_at_ms: None,
        wait: None,
        waited_ms: Default::default(),
    }
}

/// Runs `history` (oldest first) and measures the tests registered in its last day.
pub fn replay(history: &[Run], scenario: Scenario) -> Outcome {
    let config = config();
    let window_start = history.last().map_or(0.0, |run| run.registered) - WINDOW_SECONDS;
    let mut walls: HashMap<String, Vec<f64>> = HashMap::new();
    let mut jobs: Vec<Job> = Vec::new();
    let mut finish: HashMap<u64, f64> = HashMap::new();
    let mut started: HashMap<u64, f64> = HashMap::new();
    let mut registered_at: HashMap<u64, f64> = HashMap::new();
    let mut spec: HashMap<u64, Run> = HashMap::new();
    let mut waits = Vec::new();
    let mut cheap_waits = Vec::new();

    let mut primed = std::collections::BTreeSet::new();
    let mut arrivals = Vec::new();
    for run in history {
        if run.registered < window_start {
            walls.entry(run.key.clone()).or_default().push(run.ran);
            if run.test && primed.insert(run.workspace.clone()) {
                let sequence = jobs.len() as u64 + 1;
                let mut built = job(sequence, request(run, sequence, true, false), "finished");
                built.code = Some(0);
                built.server = Some(NativeServer {
                    identity: identity(2),
                    output_base: run.workspace.clone(),
                    workspace: run.workspace.clone(),
                    version: "9.2.0".into(),
                });
                jobs.push(built);
            }
        } else {
            arrivals.push(run.clone());
        }
    }
    let mut arrivals = arrivals.into_iter().peekable();
    let mut now = window_start;
    loop {
        let next_arrival = arrivals.peek().map(|run| run.registered);
        let next_finish = finish.values().copied().fold(f64::INFINITY, f64::min);
        let next = match (next_arrival, next_finish.is_finite()) {
            (Some(arrival), true) => arrival.min(next_finish),
            (Some(arrival), false) => arrival,
            (None, true) => next_finish,
            (None, false) => break,
        };
        now = now.max(next);
        let done: Vec<u64> = finish
            .iter()
            .filter(|(_, end)| **end <= now)
            .map(|(sequence, _)| *sequence)
            .collect();
        for sequence in done {
            finish.remove(&sequence);
            let job = jobs
                .iter_mut()
                .find(|job| job.sequence == sequence)
                .unwrap();
            job.state = "finished".into();
            job.code = Some(0);
            job.server = Some(NativeServer {
                identity: identity(2),
                output_base: job.request.workspace.clone(),
                workspace: job.request.workspace.clone(),
                version: "9.2.0".into(),
            });
            let run = &spec[&sequence];
            walls.entry(run.key.clone()).or_default().push(run.ran);
            if run.test && registered_at[&sequence] >= window_start {
                let wait = started[&sequence] - registered_at[&sequence];
                waits.push(wait);
                if run.ran <= 20.0 {
                    cheap_waits.push(wait);
                }
            }
        }
        while arrivals.peek().is_some_and(|run| run.registered <= now) {
            let run = arrivals.next().unwrap();
            let sequence = jobs.len() as u64 + 1;
            let usage = Usage::walls(walls.get(&run.key).map_or(&[], Vec::as_slice));
            let cheap = run.ran <= 20.0;
            let predicted = scenario.improved && usage.predicts_cheap();
            let mut queued = job(
                sequence,
                request(&run, sequence, cheap, predicted),
                "queued",
            );
            queued.queued_at_ms = Some(millis(now));
            jobs.push(queued);
            registered_at.insert(sequence, run.registered);
            spec.insert(sequence, run);
        }
        loop {
            let mut resident = HashMap::new();
            if scenario.improved {
                for candidate in jobs.iter().filter(|job| job.state == "queued") {
                    let has_server = jobs.iter().any(|other| {
                        other.sequence < candidate.sequence
                            && other.state == "finished"
                            && other.request.workspace == candidate.request.workspace
                            && other.server.is_some()
                    });
                    if has_server {
                        resident.insert(candidate.request.id.clone(), SERVER_MIB);
                    }
                }
            }
            let promised = resources::promised_growth(&jobs, &HashMap::new());
            let capacity = Capacity {
                pressure: Pressure::Normal,
                drained: false,
                now_ms: millis(now),
                settle_ms: scheduler::SETTLE_MS,
                new_memory_mib: scenario.headroom_mib.saturating_sub(promised),
                resident_mib: resident,
                reason: None,
                limit: None,
            };
            let mut progressed = false;
            for sequence in scheduler::fast_lane(&jobs, &config, &capacity) {
                let job = jobs
                    .iter_mut()
                    .find(|job| job.sequence == sequence)
                    .unwrap();
                let run = &spec[&sequence];
                let queued = job.request.budget.clone();
                job.request.budget = config.fast_budget();
                job.request.prepared = true;
                if job.request.predicted_cheap {
                    job.fast = FastLane::Admitted;
                    job.state = "running".into();
                    started.insert(sequence, now);
                    finish.insert(sequence, now + run.ran);
                } else if run.ran <= CACHED_SECONDS {
                    job.fast = FastLane::Admitted;
                    job.state = "running".into();
                    started.insert(sequence, now + CHECK_SECONDS);
                    finish.insert(sequence, now + CHECK_SECONDS + run.ran);
                } else {
                    job.fast = FastLane::Declined;
                    job.request.budget = queued;
                    job.state = "queued".into();
                }
                progressed = true;
            }
            if progressed {
                continue;
            }
            for sequence in scheduler::eligible(&jobs, &capacity) {
                let job = jobs
                    .iter_mut()
                    .find(|job| job.sequence == sequence)
                    .unwrap();
                job.request.prepared = true;
                job.state = "running".into();
                job.started_at_ms = Some(millis(now));
                started.insert(sequence, now);
                finish.insert(sequence, now + spec[&sequence].ran);
                progressed = true;
            }
            if !progressed {
                break;
            }
        }
    }
    Outcome { waits, cheap_waits }
}

fn millis(seconds: f64) -> u64 {
    (seconds * 1000.0) as u64
}

pub fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    sorted.get(sorted.len() / 2).copied().unwrap_or(0.0)
}

pub fn percentile(values: &[f64], quantile: f64) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    sorted
        .get(((sorted.len() as f64) * quantile) as usize)
        .or(sorted.last())
        .copied()
        .unwrap_or(0.0)
}

fn load(directory: &std::path::Path) -> Vec<Run> {
    let mut runs = Vec::new();
    for entry in std::fs::read_dir(directory).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(nanos) = name
            .strip_suffix(".json")
            .and_then(|stem| stem.split_once('-'))
            .and_then(|(_, nanos)| nanos.parse::<f64>().ok())
        else {
            continue;
        };
        let Ok(record) = serde_json::from_slice::<serde_json::Value>(
            &std::fs::read(entry.path()).unwrap_or_default(),
        ) else {
            continue;
        };
        let command = record["command"].as_str().unwrap_or_default();
        if !matches!(command, "test" | "build") {
            continue;
        }
        let workspace = record["workspace"].as_str().unwrap_or_default();
        let targets: Vec<_> = record["targets"]
            .as_array()
            .map(|targets| {
                targets
                    .iter()
                    .filter_map(|target| target.as_str())
                    .collect()
            })
            .unwrap_or_default();
        runs.push(Run {
            registered: nanos / 1e9,
            ran: record["ran_ms"].as_f64().unwrap_or(0.0) / 1000.0,
            workspace: workspace.into(),
            key: format!("{command}\0{workspace}\0{}", targets.join("\0")),
            test: command == "test",
        });
    }
    runs.sort_by(|a, b| a.registered.total_cmp(&b.registered));
    runs
}

fn summary(label: &str, waits: &[f64]) -> String {
    format!(
        "{label:<46} n={:<5} median {:>7.1}s  p90 {:>7.1}s  total {:>6.2}h",
        waits.len(),
        median(waits),
        percentile(waits, 0.9),
        waits.iter().sum::<f64>() / 3600.0
    )
}

fn run(registered: f64, ran: f64, workspace: &str, test: bool) -> Run {
    Run {
        registered,
        ran,
        workspace: workspace.into(),
        key: format!("{workspace}{test}"),
        test,
    }
}

#[test]
fn a_cheap_test_waits_behind_builds_unless_its_live_server_is_counted() {
    let history = [
        run(0.0, 1.0, "w", true),
        run(10.0, 1.0, "w", true),
        run(50_000.0, 600.0, "b1", false),
        run(50_000.0, 600.0, "b2", false),
        run(50_010.0, 1.0, "w", true),
        run(100_000.0, 1.0, "w", true),
    ];
    let scenario = |improved| Scenario {
        headroom_mib: 5500,
        improved,
    };
    let before = replay(&history, scenario(false)).cheap_waits;
    let after = replay(&history, scenario(true)).cheap_waits;
    assert!(before.iter().any(|wait| *wait > 100.0), "{before:?}");
    assert!(after.iter().all(|wait| *wait < 10.0), "{after:?}");
}

#[test]
#[ignore = "reads the recorded history named by BAZELQUEUE_REPLAY_RUNS"]
fn replay_the_recorded_history() {
    let directory = std::env::var("BAZELQUEUE_REPLAY_RUNS").expect("BAZELQUEUE_REPLAY_RUNS");
    let history = load(std::path::Path::new(&directory));
    for headroom_mib in [3072, 6144, 9216] {
        for improved in [false, true] {
            let outcome = replay(
                &history,
                Scenario {
                    headroom_mib,
                    improved,
                },
            );
            let name = format!(
                "{} {headroom_mib} MiB",
                if improved { "fast lane " } else { "no history" }
            );
            println!("{}", summary(&name, &outcome.waits));
            println!("{}", summary("   cheap runs only", &outcome.cheap_waits));
        }
    }
}

/// Memory readings of a real Mac through the rule that sends builds back. One JSON object
/// per line: `t` in seconds, `level` and `swapped_out_pages`. Each reading is held until the
/// next one, the worst case for a rule that must not fire.
#[test]
#[ignore = "reads the memory readings named by BAZELQUEUE_REPLAY_MEMORY"]
fn replay_memory_readings_through_the_brake() {
    let path = std::env::var("BAZELQUEUE_REPLAY_MEMORY").expect("BAZELQUEUE_REPLAY_MEMORY");
    let readings: Vec<(f64, u32, u64)> = std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| {
            let value: serde_json::Value = serde_json::from_str(line).unwrap();
            (
                value["t"].as_f64().unwrap(),
                value["level"].as_u64().unwrap() as u32,
                value["swapped_out_pages"].as_u64().unwrap(),
            )
        })
        .collect();
    let start = readings[0].0;
    let mut brake = Brake::default();
    let (mut fired, mut critical) = (0, 0);
    for pair in readings.windows(2) {
        let ((at, level, pages), (next, ..)) = (pair[0], pair[1]);
        critical += u32::from(level == 4);
        let mut second = at;
        while second < next {
            brake.observe(&Sample {
                at_ms: ((second - start) * 1000.0) as u64,
                pressure: Some(level),
                swap_out_bytes: Some(pages * 16_384),
                ..Sample::default()
            });
            if let Some(shortage) = brake.shortage() {
                fired += 1;
                println!("{:.0} s: {shortage:?}", second - start);
            }
            second += 1.0;
        }
    }
    println!(
        "{} readings over {:.0} s, {critical} critical: fired {fired} times",
        readings.len(),
        readings[readings.len() - 1].0 - start
    );
}
