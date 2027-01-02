#![forbid(unsafe_code)]
//! Integrates observed intervals, not job durations (parallel jobs overlap).
use crate::protocol::WaitKind;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Hour {
    pub start_unix_ms: u64,
    pub observed_ms: u64,
    pub busy_ms: u64,
    /// Unused: 0.1.24 and older cannot read the record without it.
    #[serde(default)]
    pub reserved_cpu_percent_ms: f64,
    pub reserved_memory_percent_ms: f64,
    pub host_cpu_percent_ms: f64,
    pub host_cpu_observed_ms: u64,
    /// Milliseconds queued jobs spent waiting, summed over jobs, by what held them.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "crate::protocol::waited"
    )]
    pub waited_ms: BTreeMap<WaitKind, u64>,
    /// Measured builds that ended this hour, their summed reservations and peaks.
    #[serde(default)]
    pub measured_runs: u64,
    #[serde(default)]
    pub reserved_mib: u64,
    #[serde(default)]
    pub peak_mib: u64,
    /// Builds sent back to the queue because memory ran out.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub sent_back: u64,
}

fn is_zero(count: &u64) -> bool {
    *count == 0
}

#[derive(Clone, Debug)]
pub struct Observation {
    pub monotonic_ms: u64,
    pub unix_ms: u64,
    pub busy: bool,
    pub reserved_memory_percent: f64,
    pub host_cpu_percent: Option<f64>,
    /// Queued jobs by what holds them.
    pub waiting: BTreeMap<WaitKind, u32>,
}

/// What the retained hours say about waiting and memory.
#[derive(Debug, Default, PartialEq)]
pub struct Day {
    pub waited_ms: BTreeMap<WaitKind, u64>,
    pub measured_runs: u64,
    pub reserved_mib: u64,
    pub peak_mib: u64,
    pub sent_back: u64,
}

impl Day {
    pub fn of(hours: &[Hour]) -> Self {
        let mut day = Self::default();
        for hour in hours {
            for (kind, waited) in &hour.waited_ms {
                *day.waited_ms.entry(*kind).or_default() += waited;
            }
            day.measured_runs += hour.measured_runs;
            day.reserved_mib += hour.reserved_mib;
            day.peak_mib += hour.peak_mib;
            day.sent_back += hour.sent_back;
        }
        day
    }

    /// One line for people; None when the hours hold nothing to say.
    pub fn describe(&self) -> Option<String> {
        let hours = |ms: u64| ms as f64 / 3_600_000.0;
        let total: u64 = self.waited_ms.values().sum();
        let mut parts = Vec::new();
        if total > 0 {
            let mut reasons: Vec<_> = self.waited_ms.iter().filter(|(_, ms)| **ms > 0).collect();
            reasons.sort_by_key(|(kind, ms)| (std::cmp::Reverse(**ms), **kind));
            let reasons: Vec<_> = reasons
                .into_iter()
                .map(|(kind, ms)| {
                    format!(
                        "{} {:.1} h ({:.0}%)",
                        kind.describe(),
                        hours(*ms),
                        *ms as f64 * 100.0 / total as f64
                    )
                })
                .collect();
            parts.push(format!(
                "queued {:.1} h: {}",
                hours(total),
                reasons.join(", ")
            ));
        }
        if self.measured_runs > 0 {
            parts.push(format!(
                "{} measured builds reserved {} MiB and peaked at {} MiB on average",
                self.measured_runs,
                self.reserved_mib / self.measured_runs,
                self.peak_mib / self.measured_runs
            ));
        }
        if self.sent_back > 0 {
            parts.push(format!(
                "sent back to the queue for lack of memory: {}",
                self.sent_back
            ));
        }
        (!parts.is_empty()).then(|| format!("Last 24 h | {}", parts.join(" | ")))
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct Utilization {
    pub hours: Vec<Hour>,
    #[serde(default)]
    covered_until_ms: u64,
    #[serde(skip)]
    previous: Option<Observation>,
}

impl Utilization {
    pub fn observe(&mut self, next: Observation) {
        if let Some(previous) = self.previous.take() {
            let elapsed = next.monotonic_ms.checked_sub(previous.monotonic_ms);
            let wall = next.unix_ms.checked_sub(previous.unix_ms);
            if let (Some(elapsed), Some(wall)) = (elapsed, wall)
                && elapsed <= 5000
                && elapsed.abs_diff(wall) <= 1000
                && wall > 0
            {
                let mut cursor = previous.unix_ms.max(self.covered_until_ms);
                while cursor < next.unix_ms {
                    let start = cursor / 3_600_000 * 3_600_000;
                    let duration = (start + 3_600_000).min(next.unix_ms) - cursor;
                    let hour = self.hour(start);
                    hour.observed_ms += duration;
                    for (kind, jobs) in &previous.waiting {
                        *hour.waited_ms.entry(*kind).or_default() += u64::from(*jobs) * duration;
                    }
                    hour.busy_ms += if previous.busy { duration } else { 0 };
                    hour.reserved_memory_percent_ms +=
                        previous.reserved_memory_percent * duration as f64;
                    if let Some(cpu) = previous.host_cpu_percent.filter(|cpu| cpu.is_finite()) {
                        hour.host_cpu_percent_ms += cpu.clamp(0.0, 100.0) * duration as f64;
                        hour.host_cpu_observed_ms += duration;
                    }
                    cursor += duration;
                }
                self.covered_until_ms = self.covered_until_ms.max(next.unix_ms);
            }
        }
        let first_hour = (self.covered_until_ms / 3_600_000).saturating_sub(23) * 3_600_000;
        self.hours.retain(|hour| hour.start_unix_ms >= first_hour);
        self.hours.sort_by_key(|hour| hour.start_unix_ms);
        self.previous = Some(next);
    }
    pub fn record_run(&mut self, unix_ms: u64, reserved_mib: u64, peak_mib: u64) {
        let hour = self.hour(unix_ms / 3_600_000 * 3_600_000);
        hour.measured_runs += 1;
        hour.reserved_mib += reserved_mib;
        hour.peak_mib += peak_mib;
    }
    pub fn record_sent_back(&mut self, unix_ms: u64) {
        self.hour(unix_ms / 3_600_000 * 3_600_000).sent_back += 1;
    }
    fn hour(&mut self, start: u64) -> &mut Hour {
        match self
            .hours
            .iter()
            .position(|hour| hour.start_unix_ms == start)
        {
            Some(index) => &mut self.hours[index],
            None => {
                self.hours.push(Hour {
                    start_unix_ms: start,
                    ..Hour::default()
                });
                self.hours.sort_by_key(|hour| hour.start_unix_ms);
                self.hours
                    .iter_mut()
                    .find(|hour| hour.start_unix_ms == start)
                    .expect("the hour was just added")
            }
        }
    }
    pub fn visible_hours(&self, unix_ms: u64) -> Vec<Hour> {
        let current = unix_ms / 3_600_000 * 3_600_000;
        self.hours
            .iter()
            .filter(|hour| hour.start_unix_ms <= current)
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn observation(time: u64, busy: bool, reserved: f64) -> Observation {
        Observation {
            monotonic_ms: time,
            unix_ms: time,
            busy,
            reserved_memory_percent: reserved,
            host_cpu_percent: Some(80.0),
            waiting: BTreeMap::new(),
        }
    }
    #[test]
    fn builds_sent_back_are_counted_over_the_day() {
        let mut usage = Utilization::default();
        usage.record_sent_back(3_599_000);
        usage.record_sent_back(3_601_000);
        assert_eq!(usage.hours.len(), 2);
        assert_eq!(
            Day::of(&usage.hours).describe().unwrap(),
            "Last 24 h | sent back to the queue for lack of memory: 2"
        );
    }

    #[test]
    fn waits_add_up_per_job_and_reason_and_runs_keep_reserved_beside_measured() {
        let mut usage = Utilization::default();
        let held = |time, memory, reduced| Observation {
            waiting: [
                (WaitKind::WaitingForMemory, memory),
                (WaitKind::MemoryHeld, reduced),
            ]
            .into(),
            ..observation(time, true, 50.0)
        };
        usage.observe(held(3_598_000, 2, 0));
        usage.observe(held(3_601_000, 1, 1));
        usage.observe(held(3_603_000, 0, 0));
        usage.record_run(3_602_500, 4096, 1100);
        usage.record_run(3_603_000, 2048, 900);
        let day = Day::of(&usage.hours);
        assert_eq!(day.waited_ms[&WaitKind::WaitingForMemory], 2 * 3000 + 2000);
        assert_eq!(day.waited_ms[&WaitKind::MemoryHeld], 2000);
        assert_eq!(usage.hours[0].waited_ms[&WaitKind::WaitingForMemory], 4000);
        assert_eq!(
            (day.measured_runs, day.reserved_mib, day.peak_mib),
            (2, 6144, 2000)
        );
        assert_eq!(
            day.describe().unwrap(),
            "Last 24 h | queued 0.0 h: waiting for free memory 0.0 h (80%), memory held 0.0 h (20%) | 2 measured builds reserved 3072 MiB and peaked at 1000 MiB on average"
        );
        assert_eq!(Day::default().describe(), None);
        let restored: Utilization =
            serde_json::from_str(&serde_json::to_string(&usage).unwrap()).unwrap();
        assert_eq!(Day::of(&restored.hours), day);
    }
    #[test]
    fn integrates_overlaps_as_one_busy_interval_and_splits_hours() {
        let mut usage = Utilization::default();
        usage.observe(observation(3_599_000, true, 50.0));
        usage.observe(observation(3_601_000, true, 100.0));
        usage.observe(observation(3_602_000, false, 0.0));
        usage.observe(observation(3_603_000, false, 0.0));
        assert_eq!(usage.hours[0].busy_ms, 1000);
        let hour = &usage.hours[1];
        assert_eq!((hour.observed_ms, hour.busy_ms), (3000, 2000));
        assert_eq!(hour.reserved_memory_percent_ms, 150_000.0);
        assert_eq!(hour.host_cpu_percent_ms, 240_000.0);
    }
    #[test]
    fn restart_missing_samples_and_clock_jumps_are_unknown_not_idle() {
        let mut usage = Utilization::default();
        usage.observe(observation(0, true, 100.0));
        usage.observe(observation(1000, true, 100.0));
        let json = serde_json::to_string(&usage).unwrap();
        let mut usage: Utilization = serde_json::from_str(&json).unwrap();
        usage.observe(observation(10_000, true, 100.0));
        usage.observe(observation(11_000, false, 0.0));
        usage.observe(observation(30_000, false, 0.0));
        usage.observe(Observation {
            unix_ms: 10,
            ..observation(31_000, false, 0.0)
        });
        assert_eq!(usage.hours[0].observed_ms, 2000);
        assert_eq!(usage.hours[0].busy_ms, 2000);
    }
    #[test]
    fn clock_rewind_does_not_count_the_same_wall_interval_again_even_after_restart() {
        let mut usage = Utilization::default();
        usage.observe(Observation {
            unix_ms: 1000,
            ..observation(0, true, 100.0)
        });
        usage.observe(Observation {
            unix_ms: 2000,
            ..observation(1000, true, 100.0)
        });
        let mut usage: Utilization =
            serde_json::from_str(&serde_json::to_string(&usage).unwrap()).unwrap();
        usage.observe(Observation {
            unix_ms: 1000,
            ..observation(2000, true, 100.0)
        });
        usage.observe(Observation {
            unix_ms: 2000,
            ..observation(3000, true, 100.0)
        });
        assert_eq!(usage.hours[0].observed_ms, 1000);
    }
    #[test]
    fn a_rejected_forward_jump_does_not_suppress_corrected_clock_intervals() {
        let mut usage = Utilization::default();
        for (mono, unix) in [
            (0, 1000),
            (1000, 2000),
            (2000, 86_402_000),
            (3000, 3000),
            (4000, 4000),
        ] {
            usage.observe(Observation {
                unix_ms: unix,
                ..observation(mono, true, 100.0)
            });
        }
        assert_eq!(
            usage.hours.iter().map(|hour| hour.observed_ms).sum::<u64>(),
            2000
        );
    }
}
