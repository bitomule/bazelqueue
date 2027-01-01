#![forbid(unsafe_code)]
//! Pure admission signals. Monotonic timestamps and counters are supplied by the caller.
use crate::{config::Config, scheduler::Pressure};
use serde::{Deserialize, Serialize};

pub fn refresh_resident(
    sample: &Sample,
    resident: &mut std::collections::HashMap<String, u64>,
    read: impl FnOnce() -> std::collections::HashMap<String, u64>,
) {
    // Availability and residency must refer to the same observation. Growing
    // residency cannot release promised growth against an older free-memory value.
    if sample.available_mib.is_some() {
        *resident = read();
    }
}

/// Whose memory is already out of the free memory a job would take: its own
/// child and server, or, for a fast-lane request not yet prepared, the live
/// server of the last build in its workspace, which the check will reuse.
pub fn resident_owners(
    jobs: &[crate::protocol::Job],
    job: &crate::protocol::Job,
) -> Option<Vec<crate::platform::Identity>> {
    let awaiting_check = job.request.fast_lane && !job.request.prepared && job.server.is_none();
    if !(job.holds_metered_capacity()
        || (job.state == "queued" && (job.server.is_some() || awaiting_check)))
    {
        return None;
    }
    let mut owners: Vec<_> = job
        .child
        .iter()
        .cloned()
        .chain(job.server.iter().map(|server| server.identity.clone()))
        .collect();
    if awaiting_check {
        owners.extend(
            jobs.iter()
                .filter(|other| {
                    other.sequence < job.sequence
                        && other.request.workspace == job.request.workspace
                })
                .filter_map(|other| other.server.as_ref().map(|server| (other.sequence, server)))
                .max_by_key(|(sequence, _)| *sequence)
                .map(|(_, server)| server.identity.clone()),
        );
    }
    Some(owners)
}

pub fn promised_growth(
    jobs: &[crate::protocol::Job],
    resident: &std::collections::HashMap<String, u64>,
) -> u64 {
    jobs.iter()
        .filter(|job| job.holds_metered_capacity())
        .fold(0_u64, |total, job| {
            total.saturating_add(
                job.request
                    .budget
                    .memory_mib
                    .saturating_sub(resident.get(&job.request.id).copied().unwrap_or(0)),
            )
        })
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Sample {
    pub at_ms: u64,
    pub pressure: Option<u32>,
    pub total_mib: u64,
    pub available_mib: Option<u64>,
    /// What compressing idle pages would still free before macOS's warning level.
    pub compressible_mib: Option<u64>,
    /// Free space on the volume macOS swaps to, whatever disk the builds write to.
    pub swap_disk_free_mib: Option<u64>,
    pub swap_in_bytes: Option<u64>,
    pub swap_out_bytes: Option<u64>,
    pub swap_used_mib: Option<u64>,
    pub compressor_mib: Option<u64>,
    pub disk_free_mib: Option<u64>,
    pub cpu_busy_percent: Option<f64>,
    pub load_per_cpu: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryPressure {
    Normal,
    Warning,
    Critical,
}

impl MemoryPressure {
    pub fn name(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Warning => "warning",
            Self::Critical => "critical",
        }
    }
}

impl Sample {
    pub fn memory_pressure(&self) -> Option<MemoryPressure> {
        self.pressure.map(|level| match level {
            1 => MemoryPressure::Normal,
            2 => MemoryPressure::Warning,
            _ => MemoryPressure::Critical,
        })
    }

    /// A wrong guess here ends in swap, so it counts only while the swap volume keeps the
    /// disk margin: builds writing to another disk would hide that one filling up.
    pub fn usable_compressible_mib(&self, config: &Config) -> u64 {
        let swap_has_room = self
            .swap_disk_free_mib
            .is_some_and(|free| free >= config.disk_safety_mib);
        self.compressible_mib
            .filter(|_| config.count_compressible_memory && swap_has_room)
            .unwrap_or(0)
    }
}

/// Pages written to swap because memory was short. To delete a swap file macOS reads its
/// pages and writes them to another one, which also counts as swap-out. Both counters are
/// read apart, so a move caught halfway must not make the total fall.
pub fn swap_written_pages(swapped_out: u64, moved_between_files: u64, last: u64) -> u64 {
    swapped_out.saturating_sub(moved_between_files).max(last)
}

/// Pages of macOS's virtual memory counters.
#[derive(Clone, Copy, Debug)]
pub struct VmPages {
    /// Active, inactive and free pages, speculative included: neither wired nor compressed.
    pub uncompressed: u64,
    pub inactive: u64,
    pub anonymous: u64,
    /// Pages the compressor occupies.
    pub compressor: u64,
    /// Original pages held in them, without those already swapped out.
    pub stored: u64,
}

/// Pages that compressing would free before macOS warns. XNU warns when uncompressed
/// memory falls under half of all it can move (uncompressed plus compressor) and swaps
/// under 40 %, so the compressor may grow up to half. Every page it grows holds as many
/// original ones as its pages do now, at most two: a nearly empty compressor proves
/// nothing. Only idle anonymous pages are compressed.
pub fn compressible_pages(vm: VmPages) -> u64 {
    if vm.compressor == 0 || vm.stored <= vm.compressor {
        return 0;
    }
    let stored = vm.stored.min(vm.compressor.saturating_mul(2));
    let growth = ((vm.uncompressed.saturating_add(vm.compressor)) / 2)
        .saturating_sub(vm.compressor)
        .min(vm.inactive.min(vm.anonymous).saturating_mul(vm.compressor) / stored);
    growth.saturating_mul(stored - vm.compressor) / vm.compressor
}

/// What limits new admission. Decisions read this; `Signals::reason` is only its display text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Limit {
    MemoryUnavailable,
    SwapUnavailable,
    DiskUnavailable,
    DiskCritical,
    DiskLow,
    Swapping,
    PressureCritical,
    CpuOverload,
}

impl Limit {
    pub fn reason(self) -> &'static str {
        match self {
            Self::MemoryUnavailable => "memory sample unavailable",
            Self::SwapUnavailable => "swap sample unavailable",
            Self::DiskUnavailable => "disk sample unavailable",
            Self::DiskCritical => "disk almost full",
            Self::DiskLow => "low disk space",
            Self::Swapping => "macOS is swapping",
            Self::PressureCritical => "memory pressure (critical)",
            Self::CpuOverload => "CPU overload",
        }
    }

    pub fn about_disk(self) -> bool {
        matches!(
            self,
            Self::DiskUnavailable | Self::DiskCritical | Self::DiskLow
        )
    }

    pub fn mode(self) -> Pressure {
        match self {
            Self::CpuOverload => Pressure::Overloaded,
            Self::DiskLow | Self::Swapping | Self::PressureCritical => Pressure::Constrained,
            _ => Pressure::Held,
        }
    }
}

/// Swap that macOS keeps for hours can hold the disk under the margin, so low disk only
/// serialises the queue; it stops below half the margin, where one build could fill it.
pub fn disk_limit(free_mib: Option<u64>, config: &Config) -> Option<Limit> {
    match free_mib {
        None => Some(Limit::DiskUnavailable),
        Some(free) if free < config.disk_safety_mib / 2 => Some(Limit::DiskCritical),
        Some(free) if free < config.disk_safety_mib => Some(Limit::DiskLow),
        Some(_) => None,
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Signals {
    pub sample: Sample,
    pub swap_in_mib_per_min: Option<f64>,
    pub swap_out_mib_per_min: Option<f64>,
    #[serde(default)]
    pub swap_growth_mib_per_min: Option<f64>,
    #[serde(default)]
    pub limit: Option<Limit>,
    pub reason: Option<String>,
}

/// Long enough that the pauses between macOS's swap bursts do not read as recovery.
const SWAP_WINDOW_MS: u64 = 60_000;
const SENSOR_REUSE_MS: u64 = 5000;

/// Readings of one swap sensor over the window. A rate needs two readings in it, and
/// always spreads over the whole window: a burst just after start is not a sustained rate.
#[derive(Default)]
struct SwapWindow(std::collections::VecDeque<(u64, u64)>);

impl SwapWindow {
    fn push(&mut self, at_ms: u64, value: Option<u64>) -> Option<f64> {
        let value = value?;
        if self.0.back().is_some_and(|(last, _)| at_ms <= *last) {
            return None;
        }
        self.0.push_back((at_ms, value));
        while self
            .0
            .front()
            .is_some_and(|(at, _)| at_ms.saturating_sub(*at) > SWAP_WINDOW_MS)
        {
            self.0.pop_front();
        }
        let (first, start) = *self.0.front()?;
        (first < at_ms)
            .then(|| value.saturating_sub(start) as f64 * 60_000.0 / SWAP_WINDOW_MS as f64)
    }

    /// A counter never falls unless it restarted, and no rate may span that.
    fn push_counter(&mut self, at_ms: u64, bytes: Option<u64>) -> Option<f64> {
        if bytes
            .zip(self.0.back())
            .is_some_and(|(bytes, (_, last))| bytes < *last)
        {
            self.0.clear();
        }
        self.push(at_ms, bytes).map(|rate| rate / 1_048_576.0)
    }
}

#[derive(Default)]
pub struct Monitor {
    swap_in: SwapWindow,
    swap_out: SwapWindow,
    swap_used: SwapWindow,
    memory_at: Option<u64>,
    swap_at: Option<u64>,
    overloaded: bool,
    swapping: bool,
    swap_growing: bool,
    pub signals: Signals,
}

impl Monitor {
    pub fn update(&mut self, mut sample: Sample, config: &Config) {
        let input = self
            .swap_in
            .push_counter(sample.at_ms, sample.swap_in_bytes);
        let output = self
            .swap_out
            .push_counter(sample.at_ms, sample.swap_out_bytes);
        let growth = self.swap_used.push(sample.at_ms, sample.swap_used_mib);
        let threshold = config.swap_thrashing_mib_per_min as f64;
        if let Some(rate) = growth {
            self.swap_growing = rate > threshold;
        }
        if [output, growth]
            .iter()
            .flatten()
            .any(|rate| *rate > threshold)
        {
            self.swapping = true;
            self.swap_at = Some(sample.at_ms);
        } else if output.is_some() && growth.is_some() {
            self.swapping = false;
            self.swap_at = Some(sample.at_ms);
        }
        if sample.available_mib.is_some() {
            self.memory_at = Some(sample.at_ms);
        } else if self
            .memory_at
            .is_some_and(|at| sample.at_ms.saturating_sub(at) <= SENSOR_REUSE_MS)
        {
            sample.available_mib = self.signals.sample.available_mib;
            sample.compressible_mib = self.signals.sample.compressible_mib;
            sample.total_mib = self.signals.sample.total_mib;
        }
        // Losing the pressure sensor cannot erase the last critical observation.
        if sample.pressure.is_none() {
            sample.pressure = self.signals.sample.pressure;
        }
        if let Some(load) = sample.load_per_cpu.filter(|load| load.is_finite()) {
            if load > 4.0 {
                self.overloaded = true;
            } else if load < 3.0 {
                self.overloaded = false;
            }
        }
        let swap_known = self
            .swap_at
            .is_some_and(|at| sample.at_ms.saturating_sub(at) <= SENSOR_REUSE_MS);
        let limit = if sample.available_mib.is_none() || sample.pressure.is_none() {
            Some(Limit::MemoryUnavailable)
        } else if !swap_known {
            Some(Limit::SwapUnavailable)
        } else if let Some(limit) = disk_limit(sample.disk_free_mib, config) {
            Some(limit)
        } else if sample.memory_pressure() == Some(MemoryPressure::Critical) {
            Some(Limit::PressureCritical)
        } else if self.swapping {
            Some(Limit::Swapping)
        } else if self.overloaded {
            Some(Limit::CpuOverload)
        } else {
            None
        };
        self.signals = Signals {
            sample,
            swap_in_mib_per_min: input,
            swap_out_mib_per_min: output,
            swap_growth_mib_per_min: growth,
            limit,
            reason: limit.map(|limit| limit.reason().to_owned()),
        };
    }

    pub fn mode(&self) -> Pressure {
        self.signals.limit.map_or(Pressure::Normal, Limit::mode)
    }

    /// Steady swap-out with flat occupancy is macOS trading old pages; growth is new demand.
    pub fn swap_growing(&self) -> bool {
        self.swap_growing
    }

    pub fn headroom(&self, config: &Config) -> u64 {
        let sample = &self.signals.sample;
        sample
            .available_mib
            .unwrap_or(0)
            .saturating_add(sample.usable_compressible_mib(config))
            .saturating_sub(config.memory_safety_mib.max(sample.total_mib / 20))
    }
}

const LANE_RUNS: usize = 3;
const LANES: usize = 512;

#[derive(Serialize, Deserialize)]
struct LaneRuns {
    /// Peak footprints; resident-size peaks of older versions are dropped.
    #[serde(default, rename = "footprint_peaks_mib")]
    peaks_mib: Vec<u64>,
    finished: u64,
}

/// Peak resident memory of recent builds per output base, server and children included.
#[derive(Default, Serialize, Deserialize)]
pub struct LaneMemory {
    lanes: std::collections::BTreeMap<String, LaneRuns>,
    finished: u64,
    #[serde(skip)]
    running: std::collections::HashMap<String, (String, u64)>,
}

impl LaneMemory {
    /// Folds one reading of every running build; one missing from it has ended.
    /// Returns the measured runs that ended, with their peak, to be persisted.
    pub fn observe(
        &mut self,
        readings: impl IntoIterator<Item = (String, String, u64)>,
    ) -> Vec<(String, u64)> {
        let mut running = std::collections::HashMap::new();
        for (id, lane, resident) in readings {
            let peak = self.running.remove(&id).map_or(0, |(_, peak)| peak);
            running.insert(id, (lane, peak.max(resident)));
        }
        let ended = std::mem::replace(&mut self.running, running);
        let mut measured = Vec::new();
        for (id, (lane, peak)) in ended.into_iter().filter(|(_, (_, peak))| *peak > 0) {
            measured.push((id, peak));
            self.finished += 1;
            let runs = self.lanes.entry(lane).or_insert(LaneRuns {
                peaks_mib: Vec::new(),
                finished: 0,
            });
            runs.finished = self.finished;
            runs.peaks_mib.push(peak);
            if runs.peaks_mib.len() > LANE_RUNS {
                runs.peaks_mib.remove(0);
            }
        }
        while self.lanes.len() > LANES {
            let oldest = self
                .lanes
                .iter()
                .min_by_key(|(_, runs)| runs.finished)
                .map(|(lane, _)| lane.clone())
                .expect("lanes is not empty");
            self.lanes.remove(&oldest);
        }
        measured
    }

    /// What a new build in this lane should reserve: its recent peak plus a quarter.
    pub fn needed_mib(&self, lane: &str) -> Option<u64> {
        let peak = self.lanes.get(lane)?.peaks_mib.iter().copied().max()?;
        Some(peak.saturating_add(peak / 4))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const PLENTY: u64 = 1 << 20;
    fn identity(pid: u32) -> crate::platform::Identity {
        crate::platform::Identity {
            pid,
            birth: "test".into(),
        }
    }
    fn workspace_job(sequence: u64, workspace: &str, server: Option<u32>) -> crate::protocol::Job {
        crate::protocol::Job {
            sequence,
            request: crate::protocol::Request {
                id: sequence.to_string(),
                owner: identity(1),
                lane: workspace.into(),
                command: "test".into(),
                budget: crate::protocol::Budget {
                    cpu: 1,
                    memory_mib: 512,
                    exclusive: false,
                    estimate: None,
                },
                prepared: false,
                workspace: workspace.into(),
                fast_lane: true,
                predicted_cheap: false,
                predicted_wall_ms: None,
                priority: Default::default(),
            },
            state: "finished".into(),
            child: None,
            server: server.map(|pid| crate::protocol::NativeServer {
                identity: identity(pid),
                output_base: workspace.into(),
                workspace: workspace.into(),
                version: "9.2.0".into(),
            }),
            code: Some(0),
            cancel: false,
            reason: None,
            retiring_server: None,
            fast: Default::default(),
            passed: 0,
            progress: None,
            stall: None,
            queued_at_ms: None,
            started_at_ms: None,
            wait: None,
            waited_ms: Default::default(),
        }
    }
    #[test]
    fn a_fast_lane_request_is_measured_with_the_last_server_of_its_workspace() {
        let mut candidate = workspace_job(4, "w", None);
        candidate.state = "queued".into();
        let jobs = vec![
            workspace_job(1, "w", Some(10)),
            workspace_job(2, "w", Some(20)),
            workspace_job(3, "x", Some(30)),
            candidate.clone(),
        ];
        assert_eq!(resident_owners(&jobs, &candidate), Some(vec![identity(20)]));
        assert_eq!(resident_owners(&jobs, &jobs[0]), None);
        let mut ordinary = candidate;
        ordinary.request.fast_lane = false;
        assert_eq!(resident_owners(&jobs, &ordinary), None);
    }
    fn sample(at_ms: u64, pressure: u32, counter: u64) -> Sample {
        Sample {
            at_ms,
            pressure: Some(pressure),
            total_mib: 18000,
            available_mib: Some(6000),
            swap_in_bytes: Some(counter),
            swap_out_bytes: Some(counter),
            swap_used_mib: Some(0),
            disk_free_mib: Some(PLENTY),
            ..Sample::default()
        }
    }
    fn settled(config: &Config, pressure: u32) -> Monitor {
        let mut monitor = Monitor::default();
        monitor.update(sample(0, pressure, 0), config);
        monitor.update(sample(1000, pressure, 0), config);
        monitor
    }
    #[test]
    fn warning_alone_limits_nothing_and_critical_reduces_until_the_next_safe_sample() {
        let config = Config::default();
        let mut monitor = settled(&config, 1);
        assert_eq!(monitor.mode(), Pressure::Normal);
        monitor.update(sample(2000, 2, 0), &config);
        assert_eq!(monitor.signals.limit, None);
        assert_eq!(monitor.mode(), Pressure::Normal);
        monitor.update(sample(3000, 4, 0), &config);
        assert_eq!(monitor.signals.limit, Some(Limit::PressureCritical));
        assert_eq!(monitor.mode(), Pressure::Constrained);
        monitor.update(sample(4000, 1, 0), &config);
        assert_eq!(monitor.mode(), Pressure::Normal);
    }
    #[test]
    fn emptying_a_swap_file_is_not_writing_to_swap() {
        // First and last were read while the queue held for "swapping" and swap shrank;
        // the one between catches a move halfway.
        let config = Config::default();
        let mut monitor = Monitor::default();
        let mut written = 0;
        for (second, swapped_out, moved) in [
            (0, 2_459_029, 353_197),
            (30, 2_470_000, 364_500),
            (60, 2_477_776, 371_944),
        ] {
            written = swap_written_pages(swapped_out, moved, written);
            let reading = Sample {
                swap_out_bytes: Some(written * 16_384),
                ..sample(second * 1000, 1, 0)
            };
            monitor.update(reading, &config);
        }
        assert_eq!(written, 2_105_832);
        assert_eq!(monitor.signals.swap_out_mib_per_min, Some(0.0));
        assert_eq!(monitor.mode(), Pressure::Normal);
        assert_eq!(swap_written_pages(2_480_000, 371_944, written), 2_108_056);
    }
    /// Read on an 18 GiB Mac with normal pressure while builds waited for free memory.
    const MEASURED: VmPages = VmPages {
        uncompressed: 659_982,
        inactive: 305_720,
        anonymous: 375_916,
        compressor: 274_849,
        stored: 500_413,
    };
    #[test]
    fn memory_compressing_would_free_ends_at_the_warning_level() {
        let freed = compressible_pages(MEASURED);
        assert_eq!(freed * 16 / 1024, 2153);
        let at_warning = VmPages {
            uncompressed: 400_000,
            compressor: 400_000,
            stored: 800_000,
            ..MEASURED
        };
        assert_eq!(compressible_pages(at_warning), 0);
    }
    #[test]
    fn only_idle_anonymous_pages_and_a_compressor_that_saves_memory_count() {
        let idle = |inactive, anonymous| VmPages {
            inactive,
            anonymous,
            ..MEASURED
        };
        assert_eq!(compressible_pages(idle(0, 375_916)), 0);
        assert_eq!(compressible_pages(idle(305_720, 0)), 0);
        assert!(compressible_pages(idle(10_000, 375_916)) < 10_000);
        let holding = |compressor, stored| VmPages {
            compressor,
            stored,
            ..MEASURED
        };
        assert_eq!(compressible_pages(holding(0, 0)), 0);
        assert_eq!(compressible_pages(holding(1000, 900)), 0);
        assert_eq!(
            compressible_pages(holding(1000, 9000)),
            compressible_pages(holding(1000, 2000))
        );
    }
    #[test]
    fn compressible_memory_counts_only_when_allowed_and_swap_has_disk() {
        let config = Config::default();
        let measured = |compressible_mib, swap_disk_free_mib| Sample {
            compressible_mib,
            swap_disk_free_mib,
            ..sample(1000, 1, 0)
        };
        let headroom = |sample, config: &Config| {
            let mut monitor = Monitor::default();
            monitor.update(sample, config);
            monitor.headroom(config)
        };
        let margin = Some(config.disk_safety_mib);
        assert_eq!(headroom(measured(Some(2153), margin), &config), 7129);
        assert_eq!(headroom(measured(None, margin), &config), 4976);
        assert_eq!(headroom(measured(Some(2153), None), &config), 4976);
        let short = Some(config.disk_safety_mib - 1);
        assert_eq!(headroom(measured(Some(2153), short), &config), 4976);
        let off = Config {
            count_compressible_memory: false,
            ..Config::default()
        };
        assert_eq!(headroom(measured(Some(2153), margin), &off), 4976);
    }
    #[test]
    fn a_reused_memory_reading_keeps_both_of_its_figures() {
        let config = Config::default();
        let mut monitor = Monitor::default();
        let complete = Sample {
            compressible_mib: Some(2153),
            swap_disk_free_mib: Some(PLENTY),
            ..sample(1000, 1, 0)
        };
        monitor.update(complete.clone(), &config);
        let before = monitor.headroom(&config);
        let blind = Sample {
            at_ms: 2000,
            available_mib: None,
            compressible_mib: None,
            ..complete
        };
        monitor.update(blind, &config);
        assert_eq!(monitor.headroom(&config), before);
    }
    #[test]
    fn the_measured_swap_growth_reduces_admission_until_it_stops() {
        let config = Config::default();
        let measured = |at_ms, used| Sample {
            available_mib: Some(6819),
            swap_used_mib: Some(used),
            ..sample(at_ms, 2, 0)
        };
        let mut monitor = Monitor::default();
        for second in 0..=60 {
            monitor.update(measured(second * 1000, 9000 + second * 17), &config);
        }
        assert_eq!(monitor.signals.limit, Some(Limit::Swapping));
        assert_eq!(monitor.mode(), Pressure::Constrained);
        assert_eq!(monitor.signals.swap_growth_mib_per_min, Some(1020.0));
        assert!(monitor.swap_growing());
        let plateau = 9000 + 60 * 17;
        monitor.update(measured(91_000, plateau), &config);
        assert_eq!(monitor.signals.limit, Some(Limit::Swapping));
        monitor.update(measured(121_000, plateau), &config);
        assert_eq!(monitor.signals.limit, None);
        monitor.update(
            Sample {
                swap_used_mib: Some(plateau),
                ..sample(122_000, 1, 0)
            },
            &config,
        );
        assert_eq!(monitor.mode(), Pressure::Normal);
    }
    #[test]
    fn a_small_burst_right_after_start_is_not_sustained_swapping() {
        let config = Config::default();
        let mut monitor = settled(&config, 1);
        let mut next = sample(2000, 1, 0);
        next.swap_out_bytes = Some(20 * 1_048_576);
        monitor.update(next, &config);
        assert_eq!(monitor.mode(), Pressure::Normal);
    }
    #[test]
    fn swap_writes_reduce_admission_even_while_occupancy_stays_flat() {
        let config = Config::default();
        let mut monitor = settled(&config, 1);
        let mut next = sample(61_000, 1, 0);
        next.swap_out_bytes = Some(65 * 1_048_576);
        monitor.update(next, &config);
        assert_eq!(monitor.signals.limit, Some(Limit::Swapping));
        assert!(!monitor.swap_growing());
    }
    #[test]
    fn a_pause_between_swap_bursts_is_not_recovery() {
        let config = Config::default();
        let mut monitor = settled(&config, 1);
        let burst = 200 * 1_048_576;
        let mut next = sample(2000, 1, 0);
        next.swap_out_bytes = Some(burst);
        monitor.update(next.clone(), &config);
        assert_eq!(monitor.mode(), Pressure::Constrained);
        next.at_ms = 30_000;
        monitor.update(next.clone(), &config);
        assert_eq!(monitor.mode(), Pressure::Constrained);
        next.at_ms = 63_000;
        monitor.update(next, &config);
        assert_eq!(monitor.mode(), Pressure::Normal);
    }
    #[test]
    fn old_swap_and_swap_in_alone_do_not_slow_builds_down() {
        let config = Config::default();
        let mut monitor = Monitor::default();
        for second in 0..5 {
            monitor.update(
                Sample {
                    swap_used_mib: Some(9592),
                    swap_in_bytes: Some(second * 500 * 1_048_576),
                    swap_out_bytes: Some(0),
                    ..sample(second * 1000, 1, 0)
                },
                &config,
            );
        }
        assert_eq!(monitor.mode(), Pressure::Normal);
    }
    #[test]
    fn critical_pressure_outranks_swapping() {
        let config = Config::default();
        let mut monitor = settled(&config, 1);
        let mut next = sample(2000, 4, 0);
        next.swap_out_bytes = Some(200 * 1_048_576);
        monitor.update(next.clone(), &config);
        assert_eq!(monitor.signals.limit, Some(Limit::PressureCritical));
        next.at_ms = 3000;
        next.pressure = Some(2);
        monitor.update(next, &config);
        assert_eq!(monitor.signals.limit, Some(Limit::Swapping));
    }
    #[test]
    fn exact_threshold_is_not_swapping() {
        let config = Config::default();
        let mut monitor = settled(&config, 1);
        let mut next = sample(61_000, 1, 0);
        next.swap_out_bytes = Some(64 * 1_048_576);
        monitor.update(next, &config);
        assert_eq!(monitor.mode(), Pressure::Normal);
    }
    #[test]
    fn swap_that_cannot_be_measured_holds_admission() {
        let config = Config::default();
        let mut monitor = Monitor::default();
        monitor.update(sample(0, 1, 0), &config);
        assert_eq!(monitor.signals.limit, Some(Limit::SwapUnavailable));
        monitor.update(sample(1000, 1, 0), &config);
        assert_eq!(monitor.mode(), Pressure::Normal);
        let mute = |at_ms| Sample {
            swap_in_bytes: None,
            swap_out_bytes: None,
            swap_used_mib: None,
            ..sample(at_ms, 1, 0)
        };
        monitor.update(mute(6000), &config);
        assert_eq!(monitor.mode(), Pressure::Normal);
        monitor.update(mute(6001), &config);
        assert_eq!(monitor.signals.limit, Some(Limit::SwapUnavailable));
        assert_eq!(monitor.mode(), Pressure::Held);
    }
    #[test]
    fn a_swap_sensor_lost_while_swapping_holds_rather_than_reduces() {
        let config = Config::default();
        let mut monitor = settled(&config, 1);
        let mut next = sample(2000, 1, 0);
        next.swap_out_bytes = Some(200 * 1_048_576);
        monitor.update(next, &config);
        assert_eq!(monitor.signals.limit, Some(Limit::Swapping));
        monitor.update(
            Sample {
                swap_in_bytes: None,
                swap_out_bytes: None,
                swap_used_mib: None,
                ..sample(7001, 1, 0)
            },
            &config,
        );
        assert_eq!(monitor.signals.limit, Some(Limit::SwapUnavailable));
        assert_eq!(monitor.mode(), Pressure::Held);
    }
    #[test]
    fn an_almost_full_disk_stops_the_queue_even_while_macos_swaps() {
        let config = Config::default();
        let mut monitor = settled(&config, 1);
        let mut next = sample(2000, 1, 0);
        next.swap_out_bytes = Some(200 * 1_048_576);
        next.disk_free_mib = Some(config.disk_safety_mib / 2 - 1);
        monitor.update(next, &config);
        assert_eq!(monitor.signals.limit, Some(Limit::DiskCritical));
        assert_eq!(monitor.mode(), Pressure::Held);
    }
    #[test]
    fn low_disk_reduces_an_almost_full_or_unknown_one_holds() {
        let config = Config::default();
        let mut monitor = settled(&config, 1);
        let disk = |at_ms, free| Sample {
            disk_free_mib: free,
            ..sample(at_ms, 1, 0)
        };
        monitor.update(disk(2000, Some(config.disk_safety_mib - 1)), &config);
        assert_eq!(monitor.signals.limit, Some(Limit::DiskLow));
        assert_eq!(monitor.mode(), Pressure::Constrained);
        monitor.update(disk(2500, Some(config.disk_safety_mib / 2)), &config);
        assert_eq!(monitor.signals.limit, Some(Limit::DiskLow));
        monitor.update(disk(2600, Some(config.disk_safety_mib / 2 - 1)), &config);
        assert_eq!(monitor.signals.limit, Some(Limit::DiskCritical));
        assert_eq!(monitor.mode(), Pressure::Held);
        monitor.update(disk(3000, Some(config.disk_safety_mib)), &config);
        assert_eq!(monitor.mode(), Pressure::Normal);
        monitor.update(disk(4000, None), &config);
        assert_eq!(monitor.signals.limit, Some(Limit::DiskUnavailable));
    }
    #[test]
    fn a_status_reader_gets_the_typed_limit_beside_its_text() {
        let config = Config::default();
        let mut monitor = settled(&config, 4);
        monitor.update(sample(2000, 4, 0), &config);
        let json = serde_json::to_value(&monitor.signals).unwrap();
        assert_eq!(json["limit"], "pressure_critical");
        assert_eq!(json["reason"], "memory pressure (critical)");
    }
    #[test]
    fn missing_memory_expires_and_cpu_recovers_without_a_timer() {
        let config = Config::default();
        let mut monitor = settled(&config, 2);
        let missing = |at_ms| Sample {
            available_mib: None,
            total_mib: 0,
            ..sample(at_ms, 1, 0)
        };
        monitor.update(missing(6000), &config);
        assert_eq!(monitor.mode(), Pressure::Normal);
        monitor.update(missing(6001), &config);
        assert_eq!(monitor.mode(), Pressure::Held);
        let mut next = sample(7000, 1, 0);
        next.load_per_cpu = Some(4.1);
        monitor.update(next.clone(), &config);
        assert_eq!(monitor.mode(), Pressure::Overloaded);
        next.at_ms = 8000;
        next.load_per_cpu = Some(2.9);
        monitor.update(next, &config);
        assert_eq!(monitor.mode(), Pressure::Normal);
        assert_eq!(monitor.headroom(&config), 4976);
    }
    #[test]
    fn known_swapping_needs_valid_readings_to_recover() {
        let config = Config::default();
        for invalid in [
            Sample {
                at_ms: 2000,
                ..Sample::default()
            },
            sample(1000, 1, 100 * 1_048_576),
            sample(2000, 1, 0),
        ] {
            let mut monitor = Monitor::default();
            monitor.update(sample(0, 1, 0), &config);
            monitor.update(sample(1000, 1, 100 * 1_048_576), &config);
            assert_eq!(monitor.signals.limit, Some(Limit::Swapping));
            monitor.update(invalid, &config);
            assert_ne!(monitor.mode(), Pressure::Normal);
        }
    }
    #[test]
    fn stale_available_memory_keeps_its_original_residency_snapshot() {
        let mut resident = std::collections::HashMap::from([("active".into(), 0)]);
        let missing = Sample {
            at_ms: 1000,
            available_mib: None,
            ..Sample::default()
        };
        refresh_resident(&missing, &mut resident, || {
            std::collections::HashMap::from([("active".into(), 3000)])
        });
        assert_eq!(resident["active"], 0);
    }
    fn reading(id: &str, resident: u64) -> (String, String, u64) {
        (id.into(), "base".into(), resident)
    }
    #[test]
    fn a_build_leaves_its_peak_for_the_next_one_in_that_output_base() {
        let mut lanes = LaneMemory::default();
        assert!(lanes.observe([reading("a", 900)]).is_empty());
        assert!(lanes.observe([reading("a", 2000)]).is_empty());
        assert!(lanes.observe([reading("a", 1200)]).is_empty());
        assert_eq!(lanes.needed_mib("base"), None);
        assert_eq!(lanes.observe([]), vec![("a".to_owned(), 2000)]);
        assert_eq!(lanes.needed_mib("base"), Some(2500));
        assert_eq!(lanes.needed_mib("other"), None);
        let restored: LaneMemory =
            serde_json::from_str(&serde_json::to_string(&lanes).unwrap()).unwrap();
        assert_eq!(restored.needed_mib("base"), Some(2500));
    }
    #[test]
    fn an_output_base_forgets_all_but_its_latest_runs() {
        let mut lanes = LaneMemory::default();
        for (run, peak) in [4000, 1000, 1000, 1000].into_iter().enumerate() {
            lanes.observe([reading(&run.to_string(), peak)]);
        }
        lanes.observe([]);
        assert_eq!(lanes.needed_mib("base"), Some(1250));
    }
    #[test]
    fn resident_peaks_of_an_older_version_are_not_reused() {
        let old = r#"{"lanes":{"base":{"peaks_mib":[14],"finished":1}},"finished":1}"#;
        let lanes: LaneMemory = serde_json::from_str(old).unwrap();
        assert_eq!(lanes.needed_mib("base"), None);
    }
    #[test]
    fn a_build_never_measured_leaves_no_peak() {
        let mut lanes = LaneMemory::default();
        lanes.observe([reading("a", 0)]);
        assert!(lanes.observe([]).is_empty());
        assert_eq!(lanes.needed_mib("base"), None);
    }
}
