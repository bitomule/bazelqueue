#![forbid(unsafe_code)]
use crate::{
    config::Config,
    protocol::{Admission, FastLane, Job, Request, WaitKind},
    resources::Limit,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pressure {
    Normal,
    /// One build, and only with nothing else of ours running.
    Alone,
    /// No build beside the ones that run; up-to-date checks go on.
    Full,
    Held,
}

impl Pressure {
    pub fn checks(self) -> bool {
        matches!(self, Self::Normal | Self::Full)
    }
    fn adds_builds(self) -> bool {
        self == Self::Normal
    }
}

/// How long the builds behind one that starts wait to see what it takes from the Mac.
pub const SETTLE_MS: u64 = if cfg!(feature = "test-fixtures") {
    0
} else {
    30_000
};

/// How many later jobs may start ahead of one that does not fit.
const MAX_PASSES: u32 = 4;

/// The order queued metered work is served in: priority first, then arrival.
fn waiting_order(jobs: &[Job]) -> Vec<&Job> {
    let mut order: Vec<_> = jobs
        .iter()
        .filter(|job| job.state == "queued" && !job.cancel && job.metered())
        .collect();
    order.sort_by_key(|job| (job.request.priority, job.sequence));
    order
}

/// Where a queued job stands among the queued jobs, counting from 1.
pub fn queue_position(jobs: &[Job], job: &Job) -> usize {
    let key = (job.request.priority, job.sequence);
    jobs.iter()
        .filter(|other| other.state == "queued" && (other.request.priority, other.sequence) <= key)
        .count()
}

pub struct Capacity {
    pub pressure: Pressure,
    pub drained: bool,
    pub now_ms: u64,
    /// How long the next build waits after one starts; 0 starts them together.
    pub settle_ms: u64,
    /// What the Mac can give now, without the growth still promised to active work.
    pub new_memory_mib: u64,
    /// Measured memory of each job, server and children included.
    pub resident_mib: std::collections::HashMap<String, u64>,
    pub reason: Option<String>,
    pub limit: Option<Limit>,
}

impl Capacity {
    /// Whether the last build to start is too recent for the readings to tell what it takes.
    fn settling(&self, jobs: &[Job]) -> bool {
        jobs.iter().any(|job| {
            job.holds_build_capacity()
                && job.request.prepared
                && matches!(job.state.as_str(), "starting" | "running")
                && job
                    .started_at_ms
                    .is_some_and(|started| self.now_ms.saturating_sub(started) < self.settle_ms)
        })
    }

    fn beyond_resident(&self, memory_mib: u64, job: &Job) -> u64 {
        memory_mib.saturating_sub(self.resident_mib.get(&job.request.id).copied().unwrap_or(0))
    }

    /// What a fast-lane check takes from free memory: the workspace's live
    /// Bazel server, already measured for this job, is out of it.
    pub fn fast_fresh_mib(&self, config: &Config, job: &Job) -> u64 {
        self.beyond_resident(config.fast_budget().memory_mib, job)
    }

    /// What a start takes from free memory: a live server is already out of it.
    fn fresh_mib(&self, job: &Job) -> u64 {
        self.beyond_resident(job.request.budget.memory_mib, job)
    }
}

/// Gives every queued build what it needs to start: its Bazel server, or less when it is known
/// to peak at less. What it grows to is seen, not foreseen: the next build starts only once
/// the Mac has taken this one well. A grant is immutable, so running work keeps its own. A build
/// sent back because memory ran out needs all it had: its server alone would fit in what its
/// own stop freed.
pub fn size_queued(jobs: &mut [Job], config: &Config, lane_peak: impl Fn(&str) -> Option<u64>) {
    let server = config.start_memory_mib();
    for job in jobs
        .iter_mut()
        .filter(|job| job.state == "queued" && job.metered())
    {
        let estimate = job.request.budget.estimate;
        let peak = match estimate {
            Some(estimate) if estimate.measured_memory => Some(estimate.memory_mib),
            _ => lane_peak(&job.request.lane)
                .max(estimate.map(|estimate| estimate.memory_mib))
                .map(|peak| peak.max(server)),
        };
        job.request.budget.cpu = config.cpu_capacity;
        job.request.budget.memory_mib = match peak {
            Some(peak) if !job.sent_back.is_never() => peak,
            Some(peak) => peak.min(server),
            None => server,
        };
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Grants {
    pub chosen: Vec<u64>,
    /// One entry per job that started ahead of this one.
    pub overtaken: Vec<u64>,
    /// Jobs that fit, by the earlier job, which does not, that they wait for.
    pub held_for: std::collections::BTreeMap<u64, String>,
}

pub fn eligible(jobs: &[Job], capacity: &Capacity) -> Vec<u64> {
    grants(jobs, capacity).chosen
}

/// The same questions for every build: whether the Mac copes well with what runs, whether the
/// last build to start has shown what it takes, and whether the next one's server fits.
pub fn grants(jobs: &[Job], capacity: &Capacity) -> Grants {
    let mut grants = Grants::default();
    if capacity.drained {
        return grants;
    }
    let mut busy: Vec<&Request> = jobs
        .iter()
        .filter(|job| job.holds_capacity() && job.request.admission() == Admission::Maintenance)
        .map(|job| &job.request)
        .collect();
    for job in jobs
        .iter()
        .filter(|job| job.state == "queued" && !job.cancel)
    {
        match job.request.admission() {
            Admission::Immediate => grants.chosen.push(job.sequence),
            Admission::Maintenance
                if !jobs
                    .iter()
                    .filter(|other| other.holds_metered_capacity())
                    .map(|other| &other.request)
                    .chain(busy.iter().copied())
                    .any(|other| other.shares_lane(&job.request)) =>
            {
                busy.push(&job.request);
                grants.chosen.push(job.sequence);
            }
            _ => {}
        }
    }
    if capacity.pressure == Pressure::Held {
        return grants;
    }
    busy.extend(
        jobs.iter()
            .filter(|job| job.holds_fast_capacity())
            .map(|job| &job.request),
    );
    let mut lanes: std::collections::BTreeSet<&str> = jobs
        .iter()
        .filter(|job| job.holds_build_capacity())
        .map(|job| job.request.lane.as_str())
        .collect();
    // Free memory is a cautious figure: with nothing of ours running, one build
    // may start on it, or big apps would stop the queue for good.
    let mut idle = !jobs.iter().any(Job::holds_metered_capacity);
    let mut free_mib = capacity.new_memory_mib;
    let mut blocker: Option<&Job> = None;
    let mut skipped = Vec::new();
    let mut passes = MAX_PASSES;
    let mut settling = capacity.settling(jobs);
    for job in waiting_order(jobs) {
        if !capacity.pressure.adds_builds() && !idle {
            break;
        }
        if settling && job.request.prepared {
            continue;
        }
        if lanes.contains(job.request.lane.as_str())
            || busy.iter().any(|other| other.shares_lane(&job.request))
        {
            continue;
        }
        let fresh = capacity.fresh_mib(job);
        if fresh > free_mib && !idle {
            blocker.get_or_insert(job);
            passes = passes.min(MAX_PASSES.saturating_sub(job.passed));
            skipped.push(job.sequence);
            continue;
        }
        if let Some(blocker) = blocker {
            if passes == 0 {
                grants
                    .held_for
                    .insert(job.sequence, blocker.request.id.clone());
                continue;
            }
            passes -= 1;
            grants.overtaken.extend_from_slice(&skipped);
        }
        idle = false;
        settling |= job.request.prepared && capacity.settle_ms > 0;
        free_mib = free_mib.saturating_sub(fresh);
        lanes.insert(&job.request.lane);
        grants.chosen.push(job.sequence);
    }
    grants
}

/// Queued fast-lane requests that may be checked now, ahead of the build queue.
/// A check runs only where Bazel has built before: a first invocation in a
/// workspace never passed one in the measured history.
pub fn fast_lane(jobs: &[Job], config: &Config, capacity: &Capacity) -> Vec<u64> {
    if capacity.drained || !capacity.pressure.checks() {
        return Vec::new();
    }
    let mut slots = jobs.iter().filter(|job| job.holds_fast_capacity()).count();
    let mut fresh_memory = 0_u64;
    let mut chosen: Vec<&Job> = Vec::new();
    for job in jobs.iter().filter(|job| {
        job.state == "queued"
            && !job.cancel
            && job.request.fast_lane
            && !job.request.prepared
            && job.fast == FastLane::Unchecked
    }) {
        let memory = capacity.fast_fresh_mib(config, job);
        if slots >= config.fast_lane_slots as usize
            || fresh_memory.saturating_add(memory) > capacity.new_memory_mib
        {
            break;
        }
        let busy = jobs
            .iter()
            .filter(|other| {
                other.holds_capacity()
                    || (other.state == "queued" && !other.cancel && other.sequence < job.sequence)
            })
            .chain(chosen.iter().copied())
            .any(|other| other.request.shares_lane(&job.request));
        let built_before = jobs.iter().any(|other| {
            other.sequence < job.sequence
                && other.request.workspace == job.request.workspace
                && matches!(other.request.command.as_str(), "build" | "test")
                && other.state == "finished"
                && other.code == Some(0)
        });
        if busy || !built_before {
            continue;
        }
        slots += 1;
        fresh_memory += memory;
        chosen.push(job);
    }
    chosen.iter().map(|job| job.sequence).collect()
}

pub fn waiting(
    job: &Job,
    jobs: &[Job],
    capacity: &Capacity,
    held_for: Option<&String>,
) -> (WaitKind, String) {
    let limited = || {
        let kind = match capacity.limit {
            Some(limit) if limit.about_disk() => WaitKind::Disk,
            Some(Limit::Busy) => WaitKind::Capacity,
            _ => WaitKind::MemoryHeld,
        };
        let reason = capacity.reason.clone();
        (
            kind,
            reason.unwrap_or_else(|| Limit::MemoryUnavailable.reason().into()),
        )
    };
    if capacity.drained {
        (WaitKind::Draining, "queue is draining".into())
    } else if job.request.admission() == Admission::Maintenance {
        (WaitKind::Maintenance, "workspace is busy".into())
    } else if capacity.pressure == Pressure::Held {
        limited()
    } else if jobs.iter().any(|other| {
        other.holds_capacity()
            && (other.request.lane == job.request.lane
                // Until it is prepared, which output base it uses is not known.
                || !job.request.prepared && other.request.shares_lane(&job.request))
    }) {
        (WaitKind::WorkspaceBusy, "workspace is busy".into())
    } else if !capacity.pressure.adds_builds() && jobs.iter().any(Job::holds_metered_capacity) {
        limited()
    } else if capacity.settling(jobs) && job.request.prepared {
        (
            WaitKind::Capacity,
            "waiting to see what the last build takes".into(),
        )
    } else if let Some(id) = held_for {
        (
            WaitKind::Reserved,
            format!("held for {id}, which waits for free memory"),
        )
    } else if capacity.fresh_mib(job) > capacity.new_memory_mib {
        (
            WaitKind::WaitingForMemory,
            format!(
                "needs {} MiB of free memory to start",
                job.request.budget.memory_mib
            ),
        )
    } else {
        (WaitKind::Capacity, "waiting for its turn".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        brake::{Cause, SentBack, Shortage},
        platform::Identity,
        protocol::{Budget, Estimate, Priority, Request},
    };
    const SLOT: u64 = 2816;
    /// The Mac of the January measurements.
    fn config() -> Config {
        Config {
            cpu_capacity: 9,
            memory_capacity_mib: 11_264,
            fast_lane_slots: 2,
            ..Config::default()
        }
    }
    fn job(sequence: u64, lane: &str, memory_mib: u64, state: &str) -> Job {
        Job {
            sequence,
            request: Request {
                priority: Priority::Normal,
                id: sequence.to_string(),
                owner: Identity {
                    pid: 1,
                    birth: "test".into(),
                },
                lane: lane.into(),
                command: "build".into(),
                budget: Budget {
                    cpu: 9,
                    memory_mib,
                    exclusive: false,
                    estimate: None,
                },
                prepared: true,
                workspace: lane.into(),
                fast_lane: false,
                predicted_cheap: false,
            },
            state: state.into(),
            child: None,
            server: None,
            code: None,
            cancel: false,
            reason: None,
            retiring_server: None,
            fast: Default::default(),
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
    fn with_priority(mut job: Job, priority: Priority) -> Job {
        job.request.priority = priority;
        job
    }
    fn free(new_memory_mib: u64) -> Capacity {
        Capacity {
            pressure: Pressure::Normal,
            drained: false,
            now_ms: 0,
            settle_ms: 0,
            new_memory_mib,
            resident_mib: Default::default(),
            reason: None,
            limit: None,
        }
    }
    fn plenty() -> Capacity {
        free(1 << 20)
    }
    fn limited(pressure: Pressure, limit: Limit) -> Capacity {
        Capacity {
            pressure,
            limit: Some(limit),
            reason: Some(limit.reason().into()),
            ..plenty()
        }
    }
    fn started(grants: Grants) -> (Vec<u64>, Vec<u64>) {
        (grants.chosen, grants.overtaken)
    }
    fn why(job: &Job, jobs: &[Job], capacity: &Capacity) -> String {
        waiting(job, jobs, capacity, None).1
    }
    #[test]
    fn a_build_sent_back_waits_first_in_line_for_all_the_memory_it_had() {
        let mut returned = measured(job(2, "returned", SLOT, "queued"), 6000, true);
        returned.sent_back = SentBack::Done(Shortage {
            cause: Cause::Memory,
            lasted_ms: 10_000,
            swapped_out_mib: 0,
            swap_used_mib: None,
            swap_disk_free_mib: None,
        });
        let mut jobs = vec![
            job(1, "older", SLOT, "running"),
            returned,
            job(3, "later", SLOT, "queued"),
        ];
        size_queued(&mut jobs, &config(), |_| None);
        assert_eq!(jobs[1].request.budget.memory_mib, 6000);
        let freed_by_its_stop = Capacity {
            new_memory_mib: 5900,
            ..plenty()
        };
        assert_eq!(queue_position(&jobs, &jobs[1]), 1);
        assert_eq!(
            started(grants(&jobs, &freed_by_its_stop)),
            (vec![3], vec![2])
        );
        jobs[1].passed = MAX_PASSES;
        assert_eq!(started(grants(&jobs, &freed_by_its_stop)), (vec![], vec![]));
        assert_eq!(
            why(&jobs[1], &jobs, &freed_by_its_stop),
            "needs 6000 MiB of free memory to start"
        );
        jobs[0].state = "finished".into();
        assert_eq!(eligible(&jobs, &freed_by_its_stop)[0], 2);
    }
    fn measured(mut job: Job, memory_mib: u64, own: bool) -> Job {
        job.request.budget.estimate = Some(Estimate {
            cpu: 9,
            memory_mib,
            measured_memory: own,
        });
        job
    }
    fn sized(mut job: Job, lane_peak: Option<u64>) -> u64 {
        size_queued(std::slice::from_mut(&mut job), &config(), |_| lane_peak);
        job.request.budget.memory_mib
    }

    #[test]
    fn a_build_needs_its_server_to_start_or_less_when_it_peaks_at_less() {
        let queued = || job(1, "a", 1, "queued");
        assert_eq!(sized(queued(), None), 1536);
        assert_eq!(sized(queued(), Some(2000)), 1536);
        assert_eq!(sized(queued(), Some(500)), 1536);
        assert_eq!(sized(measured(queued(), 700, true), Some(2000)), 700);
        assert_eq!(sized(measured(queued(), 11_264, true), None), 1536);
        assert_eq!(sized(measured(queued(), 700, false), None), 1536);
    }
    #[test]
    fn running_work_keeps_its_grant() {
        assert_eq!(sized(job(1, "a", 300, "running"), Some(2000)), 300);
    }
    #[test]
    fn work_whose_arguments_cannot_be_read_is_sized_and_admitted_like_any_other() {
        let mut opaque = job(2, "b", 1, "queued");
        opaque.request.budget.exclusive = true;
        assert_eq!(sized(opaque.clone(), Some(2000)), 1536);
        opaque.request.budget.memory_mib = 2000;
        let jobs = vec![
            job(1, "a", SLOT, "running"),
            opaque,
            job(3, "c", 1000, "queued"),
        ];
        assert_eq!(eligible(&jobs, &free(3000)), vec![2, 3]);
    }

    #[test]
    fn two_large_builds_run_together_when_both_servers_fit() {
        let large = |sequence, lane| {
            let mut job = measured(job(sequence, lane, 1, "queued"), 6000, true);
            size_queued(std::slice::from_mut(&mut job), &config(), |_| None);
            job
        };
        let jobs = vec![large(1, "a"), large(2, "b")];
        assert_eq!(eligible(&jobs, &free(2 * 1536)), vec![1, 2]);
        assert_eq!(eligible(&jobs, &free(2 * 1536 - 1)), vec![1]);
        let mut running = jobs.clone();
        running[0].state = "running".into();
        let grown = Capacity {
            resident_mib: [("1".to_owned(), 7000)].into(),
            ..free(1536)
        };
        assert_eq!(eligible(&running, &grown), vec![2]);
    }
    #[test]
    fn as_many_builds_start_as_the_free_memory_holds() {
        let jobs: Vec<_> = (1..=6)
            .map(|sequence| job(sequence, &sequence.to_string(), 1536, "queued"))
            .collect();
        assert_eq!(eligible(&jobs, &free(5 * 1536)), vec![1, 2, 3, 4, 5]);
        assert_eq!(eligible(&jobs, &free(1536)), vec![1]);
    }
    #[test]
    fn the_next_build_waits_until_the_last_one_has_taken_its_memory() {
        let mut jobs = vec![job(1, "a", SLOT, "queued"), job(2, "b", SLOT, "queued")];
        let after = |jobs: &[Job], available: u64, taken: u64| {
            let resident = [("1".to_owned(), taken)].into();
            let free_mib = available - taken;
            let promised = crate::resources::promised_growth(jobs, &resident);
            eligible(
                jobs,
                &Capacity {
                    resident_mib: resident,
                    ..free(free_mib.saturating_sub(promised))
                },
            )
        };
        assert_eq!(after(&jobs, 5000, 0), vec![1]);
        jobs[0].state = "running".into();
        assert!(after(&jobs, 5000, 0).is_empty());
        assert!(after(&jobs, 5000, 2000).is_empty());
        assert_eq!(after(&jobs, 2 * SLOT, 2000), vec![2]);
        assert!(after(&jobs, 2 * SLOT, SLOT + 1).is_empty());
    }
    #[test]
    fn a_live_server_is_not_asked_to_fit_in_free_memory_a_second_time() {
        let jobs = vec![job(1, "a", 300, "running"), job(2, "b", 1400, "queued")];
        assert!(eligible(&jobs, &free(300)).is_empty());
        let warm = Capacity {
            resident_mib: [("2".to_owned(), 1200)].into(),
            ..free(300)
        };
        assert_eq!(eligible(&jobs, &warm), vec![2]);
    }
    #[test]
    fn one_build_starts_on_an_idle_queue_short_of_free_memory() {
        let mut jobs = vec![job(1, "a", SLOT, "queued"), job(2, "b", SLOT, "queued")];
        assert_eq!(eligible(&jobs, &free(0)), vec![1]);
        jobs[0].state = "running".into();
        assert!(eligible(&jobs, &free(0)).is_empty());
    }

    #[test]
    fn a_busy_mac_adds_no_build_to_those_that_run_and_keeps_checking_what_is_up_to_date() {
        for (limit, kind) in [
            (Limit::Busy, WaitKind::Capacity),
            (Limit::Swapping, WaitKind::MemoryHeld),
        ] {
            let full = limited(limit.mode(), limit);
            let mut jobs = vec![
                built(1, "w", 0),
                job(2, "a", 1536, "queued"),
                candidate(3, "w"),
            ];
            assert_eq!(eligible(&jobs, &full), vec![2]);
            jobs[1].state = "running".into();
            assert!(eligible(&jobs, &full).is_empty());
            assert_eq!(fast_lane(&jobs, &config(), &full), vec![3]);
            assert_eq!(
                waiting(&jobs[2], &jobs, &full, None),
                (kind, limit.reason().into())
            );
        }
    }
    #[test]
    fn a_build_not_prepared_yet_says_its_workspace_is_busy_while_another_one_builds_there() {
        let mut jobs = vec![job(1, "a", 1536, "running"), job(2, "b", 1536, "queued")];
        jobs[1].request.workspace = jobs[0].request.workspace.clone();
        assert_eq!(why(&jobs[1], &jobs, &plenty()), "waiting for its turn");
        jobs[1].request.prepared = false;
        assert_eq!(why(&jobs[1], &jobs, &plenty()), "workspace is busy");
    }
    #[test]
    fn the_next_build_starts_once_the_last_one_has_shown_what_it_takes() {
        let after = |now_ms| Capacity {
            now_ms,
            settle_ms: 30_000,
            ..plenty()
        };
        let mut jobs: Vec<_> = (1..=3)
            .map(|sequence| job(sequence, &sequence.to_string(), 1536, "queued"))
            .collect();
        assert_eq!(eligible(&jobs, &after(0)), vec![1]);
        jobs[0].state = "running".into();
        jobs[0].started_at_ms = Some(1000);
        assert!(eligible(&jobs, &after(30_999)).is_empty());
        assert_eq!(
            why(&jobs[1], &jobs, &after(30_999)),
            "waiting to see what the last build takes"
        );
        assert_eq!(eligible(&jobs, &after(31_000)), vec![2]);
        jobs[1].request.prepared = false;
        assert_eq!(eligible(&jobs, &after(2000)), vec![2]);
        jobs[1].request.prepared = true;
        jobs[0].state = "finished".into();
        assert_eq!(eligible(&jobs, &after(2000)), vec![2]);
    }

    #[test]
    fn critical_pressure_and_low_disk_start_one_build_and_only_with_nothing_running() {
        for limit in [Limit::PressureCritical, Limit::DiskLow] {
            let alone = limited(Pressure::Alone, limit);
            let mut jobs = vec![
                job(1, "a", 1000, "queued"),
                with_priority(job(2, "b", 1000, "queued"), Priority::High),
            ];
            assert_eq!(eligible(&jobs, &alone), vec![2]);
            jobs[1].state = "running".into();
            assert!(eligible(&jobs, &alone).is_empty());
            jobs[1].fast = FastLane::Admitted;
            assert!(eligible(&jobs, &alone).is_empty());
            assert_eq!(why(&jobs[0], &jobs, &alone), limit.reason());
        }
    }
    #[test]
    fn disk_and_memory_waits_name_their_own_reason() {
        let jobs = vec![job(1, "a", 1000, "running"), job(2, "b", 1000, "queued")];
        let kind = |capacity: &Capacity| waiting(&jobs[1], &jobs, capacity, None).0;
        for (pressure, limit, expected) in [
            (Pressure::Alone, Limit::DiskLow, WaitKind::Disk),
            (Pressure::Held, Limit::DiskCritical, WaitKind::Disk),
            (
                Pressure::Alone,
                Limit::PressureCritical,
                WaitKind::MemoryHeld,
            ),
            (
                Pressure::Held,
                Limit::MemoryUnavailable,
                WaitKind::MemoryHeld,
            ),
        ] {
            assert_eq!(kind(&limited(pressure, limit)), expected);
        }
        assert_eq!(kind(&free(999)), WaitKind::WaitingForMemory);
        assert_eq!(
            why(&jobs[1], &jobs, &free(999)),
            "needs 1000 MiB of free memory to start"
        );
    }
    #[test]
    fn a_blind_sensor_or_a_full_disk_holds_every_build() {
        let jobs = vec![job(1, "a", 1000, "queued")];
        let held = limited(Pressure::Held, Limit::MemoryUnavailable);
        assert!(eligible(&jobs, &held).is_empty());
        assert_eq!(why(&jobs[0], &jobs, &held), "memory sample unavailable");
    }

    #[test]
    fn a_high_priority_job_starts_before_older_normal_and_low_jobs() {
        let jobs = vec![
            job(1, "a", 1000, "running"),
            with_priority(job(2, "b", 1000, "queued"), Priority::Low),
            job(3, "c", 1000, "queued"),
            with_priority(job(4, "d", 1000, "queued"), Priority::High),
        ];
        assert_eq!(started(grants(&jobs, &free(1000))), (vec![4], vec![]));
    }
    #[test]
    fn equal_priorities_keep_arrival_order() {
        let jobs = vec![
            with_priority(job(1, "a", 1, "queued"), Priority::High),
            job(2, "b", 1, "queued"),
            with_priority(job(3, "c", 1, "queued"), Priority::High),
            job(4, "d", 1, "queued"),
        ];
        let order: Vec<_> = waiting_order(&jobs)
            .into_iter()
            .map(|job| job.sequence)
            .collect();
        assert_eq!(order, vec![1, 3, 2, 4]);
        assert_eq!(queue_position(&jobs, &jobs[2]), 2);
        assert_eq!(queue_position(&jobs, &jobs[1]), 3);
    }
    #[test]
    fn a_high_priority_job_goes_before_an_older_normal_one_of_the_same_workspace() {
        let jobs = vec![
            job(1, "a", 1, "queued"),
            with_priority(job(2, "a", 1, "queued"), Priority::High),
        ];
        assert_eq!(eligible(&jobs, &plenty()), vec![2]);
    }
    #[test]
    fn a_smaller_build_passes_one_that_does_not_fit_only_a_bounded_number_of_times() {
        let mut jobs = vec![
            job(1, "a", 1000, "running"),
            with_priority(job(2, "b", SLOT, "queued"), Priority::High),
            job(3, "c", 1000, "queued"),
        ];
        assert_eq!(started(grants(&jobs, &free(2000))), (vec![3], vec![2]));
        jobs[1].passed = MAX_PASSES;
        let held = grants(&jobs, &free(2000));
        assert!(held.chosen.is_empty());
        assert_eq!(
            waiting(&jobs[2], &jobs, &free(2000), held.held_for.get(&3)),
            (
                WaitKind::Reserved,
                "held for 2, which waits for free memory".into()
            )
        );
    }
    #[test]
    fn one_round_cannot_spend_more_passes_than_the_job_has_left() {
        let mut jobs = vec![
            job(1, "a", 1000, "running"),
            job(2, "b", SLOT, "queued"),
            job(3, "c", 1000, "queued"),
            job(4, "d", 1000, "queued"),
        ];
        jobs[1].passed = MAX_PASSES - 1;
        assert_eq!(started(grants(&jobs, &free(2500))), (vec![3], vec![2]));
    }
    #[test]
    fn a_job_whose_workspace_is_busy_is_not_passed_and_stops_nobody() {
        let mut jobs = vec![
            job(1, "a", 1000, "running"),
            job(2, "a", 1000, "queued"),
            job(3, "b", 1000, "queued"),
        ];
        jobs[1].passed = MAX_PASSES;
        assert_eq!(started(grants(&jobs, &plenty())), (vec![3], vec![]));
        assert_eq!(why(&jobs[1], &jobs, &plenty()), "workspace is busy");
    }

    fn command(sequence: u64, lane: &str, command: &str, state: &str) -> Job {
        let mut job = job(sequence, lane, 1, state);
        job.request.command = command.into();
        job.request.budget = config().request_budget(job.request.admission(), false);
        job
    }
    #[test]
    fn read_only_commands_never_wait_for_build_capacity() {
        let jobs = vec![
            job(1, "a", SLOT, "running"),
            job(2, "b", SLOT, "queued"),
            command(3, "a", "info", "queued"),
            command(4, "c", "cquery", "queued"),
            command(5, "d", "version", "queued"),
        ];
        assert_eq!(eligible(&jobs, &free(0)), vec![3, 4, 5]);
        let held = limited(Pressure::Held, Limit::DiskCritical);
        assert_eq!(eligible(&jobs, &held), vec![3, 4, 5]);
        let drained = Capacity {
            drained: true,
            ..plenty()
        };
        assert!(eligible(&jobs, &drained).is_empty());
    }
    #[test]
    fn running_read_only_commands_take_nothing_from_builds() {
        let jobs = vec![
            command(1, "a", "query", "running"),
            command(2, "b", "info", "running"),
            job(3, "a", 1000, "queued"),
            job(4, "b", 1000, "queued"),
        ];
        assert_eq!(eligible(&jobs, &free(2000)), vec![3, 4]);
    }
    #[test]
    fn clean_waits_only_for_its_own_workspace() {
        let mut unprepared = command(3, "a-workspace", "clean", "queued");
        unprepared.request.workspace = "a".into();
        unprepared.request.prepared = false;
        let jobs = vec![
            job(1, "a", SLOT, "running"),
            command(2, "b", "clean", "queued"),
            unprepared,
            job(4, "b", 1000, "queued"),
            job(5, "c", 1000, "queued"),
        ];
        assert_eq!(eligible(&jobs, &free(0)), vec![2]);
        assert_eq!(why(&jobs[2], &jobs, &plenty()), "workspace is busy");
        let mut idle = jobs.clone();
        idle[0].state = "finished".into();
        assert_eq!(eligible(&idle, &plenty()), vec![2, 3, 5]);
        let mut cleaning = idle;
        cleaning[1].state = "running".into();
        cleaning[2].state = "running".into();
        assert_eq!(eligible(&cleaning, &plenty()), vec![5]);
    }

    fn candidate(sequence: u64, lane: &str) -> Job {
        let mut job = job(sequence, lane, SLOT, "queued");
        job.request.prepared = false;
        job.request.fast_lane = true;
        job
    }
    fn built(sequence: u64, lane: &str, code: i32) -> Job {
        let mut job = job(sequence, lane, 1, "finished");
        job.code = Some(code);
        job
    }
    #[test]
    fn fast_lane_checks_pass_a_full_build_queue_where_bazel_built_before() {
        let jobs = vec![
            built(1, "w", 0),
            job(2, "other", SLOT, "running"),
            job(3, "x", SLOT, "queued"),
            candidate(4, "w"),
        ];
        assert!(eligible(&jobs, &free(1536)).is_empty());
        assert_eq!(fast_lane(&jobs, &config(), &free(1536)), vec![4]);
    }
    #[test]
    fn fast_lane_waits_for_history_slots_memory_and_a_free_workspace() {
        let config = config();
        let both = vec![
            built(1, "w", 0),
            built(2, "v", 0),
            candidate(3, "w"),
            candidate(4, "v"),
        ];
        assert_eq!(fast_lane(&both, &config, &plenty()), vec![3, 4]);

        let first_time = vec![built(1, "w", 1), candidate(2, "w"), candidate(3, "v")];
        assert!(fast_lane(&first_time, &config, &plenty()).is_empty());

        let single = Config {
            fast_lane_slots: 1,
            ..config.clone()
        };
        assert_eq!(fast_lane(&both, &single, &plenty()), vec![3]);
        let off = Config {
            fast_lane_slots: 0,
            ..config.clone()
        };
        assert!(fast_lane(&both, &off, &plenty()).is_empty());

        let mut checking = both.clone();
        checking[2].state = "preparing".into();
        checking[2].fast = FastLane::Checking {
            queued: config.budget(true),
        };
        assert_eq!(fast_lane(&checking, &config, &plenty()), vec![4]);
        assert!(fast_lane(&checking, &single, &plenty()).is_empty());

        let mut declined = both.clone();
        declined[2].fast = FastLane::Declined;
        assert_eq!(fast_lane(&declined, &config, &plenty()), vec![4]);

        let mut busy = both.clone();
        busy.push(job(5, "w", 2, "running"));
        assert_eq!(fast_lane(&busy, &config, &plenty()), vec![4]);

        let one = config.fast_budget().memory_mib;
        assert_eq!(fast_lane(&both, &config, &free(one)), vec![3]);
        assert!(fast_lane(&both, &config, &free(one - 1)).is_empty());
    }
    #[test]
    fn fast_lane_never_passes_earlier_work_queued_in_its_workspace() {
        let mut declined = job(2, "w", SLOT, "queued");
        declined.fast = FastLane::Declined;
        for earlier in [
            command(2, "w", "clean", "queued"),
            declined,
            candidate(2, "w"),
        ] {
            let jobs = vec![
                built(1, "w", 0),
                earlier,
                candidate(3, "w"),
                candidate(4, "v"),
            ];
            let chosen = fast_lane(&jobs, &config(), &plenty());
            assert!(!chosen.contains(&3), "{chosen:?}");
        }
        let mut cancelled = command(2, "w", "clean", "queued");
        cancelled.cancel = true;
        let jobs = vec![built(1, "w", 0), cancelled, candidate(3, "w")];
        assert_eq!(fast_lane(&jobs, &config(), &plenty()), vec![3]);
    }
    #[test]
    fn fast_lane_stops_whenever_ordinary_admission_is_limited() {
        let jobs = vec![built(1, "w", 0), candidate(2, "w")];
        assert_eq!(fast_lane(&jobs, &config(), &plenty()), vec![2]);
        for capacity in [
            limited(Pressure::Held, Limit::DiskCritical),
            limited(Pressure::Alone, Limit::PressureCritical),
            Capacity {
                drained: true,
                ..plenty()
            },
        ] {
            assert!(fast_lane(&jobs, &config(), &capacity).is_empty());
        }
    }
    #[test]
    fn a_live_workspace_server_is_not_fresh_memory_for_its_fast_lane_check() {
        let config = config();
        let jobs = vec![built(1, "w", 0), candidate(2, "w")];
        let server = config.fast_budget().memory_mib;
        assert!(fast_lane(&jobs, &config, &free(server - 1)).is_empty());
        let warm = |new_memory_mib| Capacity {
            resident_mib: [("2".to_owned(), 1200)].into(),
            ..free(new_memory_mib)
        };
        assert_eq!(fast_lane(&jobs, &config, &warm(server - 1200)), vec![2]);
        assert!(fast_lane(&jobs, &config, &warm(server - 1201)).is_empty());
    }
    #[test]
    fn a_fast_lane_run_holds_its_workspace() {
        let mut fast = job(1, "w", 1536, "running");
        fast.fast = FastLane::Admitted;
        let jobs = vec![
            fast.clone(),
            job(2, "w", 1000, "queued"),
            job(3, "x", 1000, "queued"),
        ];
        assert_eq!(eligible(&jobs, &free(1000)), vec![3]);
        let clean = vec![fast, command(2, "w", "clean", "queued")];
        assert!(eligible(&clean, &plenty()).is_empty());
    }
}
