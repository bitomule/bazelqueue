#![forbid(unsafe_code)]
//! When running builds must give memory back. Pure: readings and their times are supplied
//! by the caller, and nothing here counts time that no reading covers.
use crate::{
    protocol::Job,
    resources::{MemoryPressure, Sample},
};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// macOS leaves critical pressure at the level where it stops writing to swap, so staying
/// there means swapping is not keeping up. The one shortage measured that passed by itself
/// was critical for less than 4.2 seconds.
const SUSTAINED_MS: u64 = 10_000;
/// Longer than `SUSTAINED_MS`, so a moment under the level does not hide a shortage.
const WINDOW_MS: u64 = 15_000;
/// What happened between two readings further apart is not known.
const LONGEST_GAP_MS: u64 = 5_000;
/// Two swap files. Without room for the next one macOS kills the process that holds most
/// of the compressor, or asks the user to quit applications.
const SWAP_DISK_FLOOR_MIB: u64 = 2048;
/// macOS can spend its time moving the same pages in and out without ever reaching critical
/// pressure. Over a whole minute, both directions passed 40 MiB a second only while 4 builds
/// or more starved each other (load 130 to 880 on 11 cores, tests cut by their time limit);
/// writing alone, as when idle programs leave memory, is no harm.
const THRASHING_MS: u64 = 60_000;
const THRASHING_MIB_PER_SECOND: u64 = 40;

/// What macOS is running out of.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    Memory,
    SwapDisk,
}

/// The readings that proved a shortage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shortage {
    pub cause: Cause,
    /// How long it lasted within the window judged.
    pub lasted_ms: u64,
    pub swapped_out_mib: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap_used_mib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap_disk_free_mib: Option<u64>,
}

/// Whether a build was stopped to free memory. It happens once at most to each request, so
/// every build ends.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SentBack {
    #[default]
    Never,
    /// Asked to stop; its reservation stays until Bazel has.
    Stopping(Shortage),
    Done(Shortage),
}

impl SentBack {
    pub fn is_never(&self) -> bool {
        *self == Self::Never
    }
    pub fn describe(&self) -> Option<&'static str> {
        match self {
            Self::Never => None,
            Self::Stopping(_) => {
                Some("stopping to go back to the queue: the Mac ran out of memory")
            }
            Self::Done(_) => Some("sent back to the queue once: the Mac ran out of memory"),
        }
    }
}

#[derive(Clone, Copy)]
struct Reading {
    at_ms: u64,
    cause: Option<Cause>,
    swapped_in_bytes: Option<u64>,
    swapped_out_bytes: Option<u64>,
}

#[derive(Default)]
pub struct Brake {
    readings: VecDeque<Reading>,
    shortage: Option<Shortage>,
}

impl Brake {
    pub fn observe(&mut self, sample: &Sample) {
        if self
            .readings
            .back()
            .is_some_and(|last| sample.at_ms <= last.at_ms)
        {
            return;
        }
        self.readings.push_back(Reading {
            at_ms: sample.at_ms,
            cause: cause(sample),
            swapped_in_bytes: sample.swap_in_bytes,
            swapped_out_bytes: sample.swap_out_bytes,
        });
        while self
            .readings
            .front()
            .is_some_and(|first| sample.at_ms - first.at_ms > THRASHING_MS + LONGEST_GAP_MS)
        {
            self.readings.pop_front();
        }
        self.shortage = self.judge(sample).or_else(|| self.thrashing(sample));
    }

    fn judge(&self, sample: &Sample) -> Option<Shortage> {
        let recent = self.last(WINDOW_MS);
        let (first, last) = (recent.first()?, recent.last()?);
        let cause = last.cause?;
        let lasted_ms = recent
            .iter()
            .zip(recent.iter().skip(1))
            .filter(|(before, after)| before.cause.is_some() && after.cause.is_some())
            .map(|(before, after)| after.at_ms - before.at_ms)
            .filter(|gap| *gap <= LONGEST_GAP_MS)
            .sum::<u64>();
        let swapped_out = last
            .swapped_out_bytes
            .zip(first.swapped_out_bytes)
            .map_or(0, |(now, before)| now.saturating_sub(before));
        let still_short = cause == Cause::Memory || swapped_out > 0;
        (lasted_ms >= SUSTAINED_MS && still_short).then_some(Shortage {
            cause,
            lasted_ms,
            swapped_out_mib: swapped_out / 1_048_576,
            swap_used_mib: sample.swap_used_mib,
            swap_disk_free_mib: sample.swap_disk_free_mib,
        })
    }

    /// Both the whole minute and its last seconds have to be over the rate: a burst that has
    /// ended stops nothing.
    fn thrashing(&self, sample: &Sample) -> Option<Shortage> {
        if sample.memory_pressure()? == MemoryPressure::Normal {
            return None;
        }
        let over = |window_ms: u64| {
            let readings = self.last(window_ms + LONGEST_GAP_MS);
            let (first, last) = (readings.first()?, readings.last()?);
            let lasted_ms = last.at_ms - first.at_ms;
            let followed = readings
                .windows(2)
                .all(|pair| pair[1].at_ms - pair[0].at_ms <= LONGEST_GAP_MS);
            let moved_mib =
                |now: Option<u64>, before: Option<u64>| Some(now?.saturating_sub(before?) >> 20);
            let swapped_in = moved_mib(last.swapped_in_bytes, first.swapped_in_bytes)?;
            let swapped_out = moved_mib(last.swapped_out_bytes, first.swapped_out_bytes)?;
            let least = THRASHING_MIB_PER_SECOND * lasted_ms / 1000;
            (followed && lasted_ms >= window_ms && swapped_in.min(swapped_out) >= least)
                .then_some((lasted_ms, swapped_out))
        };
        over(SUSTAINED_MS)?;
        let (lasted_ms, swapped_out_mib) = over(THRASHING_MS)?;
        Some(Shortage {
            cause: Cause::Memory,
            lasted_ms,
            swapped_out_mib,
            swap_used_mib: sample.swap_used_mib,
            swap_disk_free_mib: sample.swap_disk_free_mib,
        })
    }

    fn last(&self, window_ms: u64) -> Vec<Reading> {
        let now = self.readings.back().map_or(0, |last| last.at_ms);
        self.readings
            .iter()
            .filter(|reading| now - reading.at_ms <= window_ms)
            .copied()
            .collect()
    }

    pub fn shortage(&self) -> Option<Shortage> {
        self.shortage
    }

    /// Only readings taken after a build has stopped say whether another one must.
    pub fn forget(&mut self) {
        *self = Self::default();
    }
}

fn cause(sample: &Sample) -> Option<Cause> {
    match sample.memory_pressure()? {
        MemoryPressure::Critical => Some(Cause::Memory),
        MemoryPressure::Warning
            if sample
                .swap_disk_free_mib
                .is_some_and(|free| free < SWAP_DISK_FLOOR_MIB) =>
        {
            Some(Cause::SwapDisk)
        }
        _ => None,
    }
}

/// The managed build that entered last, as long as another one keeps running: stopping the
/// only one would start it again into the same shortage.
pub fn victim(jobs: &[Job]) -> Option<u64> {
    let running: Vec<_> = jobs.iter().filter(|job| runs_managed(job)).collect();
    if running.len() < 2 {
        return None;
    }
    running
        .into_iter()
        .filter(|job| {
            job.sent_back.is_never()
                && !job.cancel
                && job.stall.is_none()
                && matches!(job.request.command.as_str(), "build" | "test")
                && job
                    .progress
                    .as_ref()
                    .is_some_and(|progress| progress.returnable)
        })
        .max_by_key(|job| (job.started_at_ms, job.sequence))
        .map(|job| job.sequence)
}

/// A build in a fast-lane slot only reads the cache: it frees nothing and proves no progress.
fn runs_managed(job: &Job) -> bool {
    job.state == "running"
        && job.holds_build_capacity()
        && !job.request.budget.exclusive
        && job.request.command != "exec"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(at_ms: u64, pressure: u32, swapped_out_mib: u64) -> Sample {
        Sample {
            at_ms,
            pressure: Some(pressure),
            swap_out_bytes: Some(swapped_out_mib * 1_048_576),
            swap_disk_free_mib: Some(17_000),
            ..Sample::default()
        }
    }
    fn judged(readings: impl IntoIterator<Item = Sample>) -> Option<Shortage> {
        let mut brake = Brake::default();
        readings
            .into_iter()
            .filter_map(|sample| {
                brake.observe(&sample);
                brake.shortage()
            })
            .last()
    }

    #[test]
    fn a_measured_spike_that_passed_by_itself_stops_nothing() {
        // 1 January 2027: time in ms, pressure level and MiB written to swap.
        let measured = [
            (617_200, 2, 0),
            (619_300, 1, 0),
            (621_400, 2, 0),
            (623_500, 4, 1075),
            (625_600, 2, 1534),
            (627_600, 2, 1534),
            (629_700, 2, 1597),
            (631_700, 2, 1597),
        ];
        assert_eq!(
            judged(measured.map(|(at, level, out)| reading(at, level, out))),
            None
        );
        // As many critical readings as could have hidden between those two seconds apart.
        let densest = (0..40).map(|second| {
            let level = if (10..14).contains(&second) { 4 } else { 2 };
            reading(second * 1000, level, second * 100)
        });
        assert_eq!(judged(densest), None);
    }

    #[test]
    fn critical_pressure_that_swapping_does_not_clear_is_a_shortage() {
        let readings = |seconds: u64| (0..=seconds).map(|at| reading(at * 1000, 4, at * 200));
        assert_eq!(judged(readings(9)), None);
        let shortage = judged(readings(10)).unwrap();
        assert_eq!(shortage.cause, Cause::Memory);
        assert_eq!(shortage.lasted_ms, 10_000);
        assert_eq!(shortage.swapped_out_mib, 2000);
    }

    #[test]
    fn a_moment_under_the_critical_level_does_not_hide_a_shortage() {
        let readings = (0..=14).map(|at| reading(at * 1000, if at == 6 { 2 } else { 4 }, 0));
        assert!(judged(readings).is_some());
    }

    #[test]
    fn a_mac_that_has_just_left_the_critical_level_keeps_its_builds() {
        let mut brake = Brake::default();
        for at in 0..=12 {
            brake.observe(&reading(at * 1000, 4, 0));
        }
        assert!(brake.shortage().is_some());
        brake.observe(&reading(13_000, 2, 0));
        assert_eq!(brake.shortage(), None);
    }

    #[test]
    fn warning_pressure_alone_is_never_a_shortage_however_long() {
        assert_eq!(
            judged((0..600).map(|at| reading(at * 1000, 2, at * 50))),
            None
        );
    }

    #[test]
    fn readings_too_far_apart_or_missing_prove_nothing() {
        assert_eq!(judged((0..10).map(|at| reading(at * 6000, 4, 0))), None);
        let blind = (0..30).map(|at| Sample {
            pressure: None,
            ..reading(at * 1000, 4, 0)
        });
        assert_eq!(judged(blind), None);
        assert_eq!(judged((0..30).map(|_| reading(1000, 4, 0))), None);
    }

    #[test]
    fn a_full_swap_disk_is_a_shortage_only_while_macos_writes_to_it() {
        let full = |at: u64, swapped_out_mib, level| Sample {
            swap_disk_free_mib: Some(SWAP_DISK_FLOOR_MIB - 1),
            ..reading(at * 1000, level, swapped_out_mib)
        };
        let shortage = judged((0..=10).map(|at| full(at, at * 20, 2))).unwrap();
        assert_eq!(shortage.cause, Cause::SwapDisk);
        assert_eq!(judged((0..=30).map(|at| full(at, 500, 2))), None);
        assert_eq!(judged((0..=30).map(|at| full(at, at * 20, 1))), None);
        let roomy = |at: u64| Sample {
            swap_disk_free_mib: Some(SWAP_DISK_FLOOR_MIB),
            ..full(at, at * 20, 2)
        };
        assert_eq!(judged((0..=30).map(roomy)), None);
    }

    fn swapping(at: u64, pressure: u32, in_mib: u64, out_mib: u64) -> Sample {
        Sample {
            swap_in_bytes: Some(in_mib * 1_048_576),
            ..reading(at * 1000, pressure, out_mib)
        }
    }

    #[test]
    fn a_minute_moving_the_same_memory_in_and_out_is_a_shortage_without_critical_pressure() {
        let both = |seconds: u64, rate: u64| {
            judged((0..=seconds).map(|at| swapping(at, 2, at * rate, at * rate)))
        };
        assert_eq!(both(59, 60), None);
        let shortage = both(60, 60).unwrap();
        assert_eq!(shortage.cause, Cause::Memory);
        assert_eq!(shortage.lasted_ms, 60_000);
        assert_eq!(shortage.swapped_out_mib, 3600);
        assert_eq!(both(600, 39), None);
    }

    #[test]
    fn swapping_one_way_or_under_normal_pressure_or_already_over_stops_nothing() {
        let minutes = |sample: fn(u64) -> Sample| judged((0..=300).map(sample));
        assert_eq!(minutes(|at| swapping(at, 2, at * 5, at * 200)), None);
        assert_eq!(minutes(|at| swapping(at, 2, at * 200, at * 5)), None);
        assert_eq!(minutes(|at| swapping(at, 1, at * 90, at * 90)), None);
        let mut brake = Brake::default();
        for at in 0..=70 {
            let moved = at.min(60) * 90;
            brake.observe(&swapping(at, 2, moved, moved));
        }
        assert_eq!(brake.shortage(), None);
        let blind = |at: u64| swapping(at * 6, 2, at * 600, at * 600);
        assert_eq!(judged((0..=40).map(blind)), None);
    }

    #[test]
    fn a_second_build_needs_readings_taken_after_the_first_one_stopped() {
        let mut brake = Brake::default();
        for at in 0..=12 {
            brake.observe(&reading(at * 1000, 4, 0));
        }
        brake.forget();
        for at in 13..=22 {
            brake.observe(&reading(at * 1000, 4, 0));
            assert_eq!(brake.shortage(), None, "second {at}");
        }
        brake.observe(&reading(23_000, 4, 0));
        assert!(brake.shortage().is_some());
    }

    fn job(sequence: u64, command: &str) -> Job {
        serde_json::from_value(serde_json::json!({
            "sequence":sequence,"state":"running","child":null,"server":null,"code":null,
            "cancel":false,"started_at_ms":sequence * 1000,"progress":{"events":null,"returnable":true},
            "request":{"id":sequence.to_string(),"owner":{"pid":1,"birth":"old"},
                "lane":sequence.to_string(),"workspace":sequence.to_string(),
                "command":command,"prepared":true,
                "budget":{"cpu":2,"memory_mib":2304,"exclusive":false}}
        }))
        .unwrap()
    }
    fn shortage() -> Shortage {
        judged((0..=10).map(|at| reading(at * 1000, 4, 0))).unwrap()
    }

    #[test]
    fn the_build_that_entered_last_goes_back_even_when_it_was_queued_first() {
        let mut jobs = vec![job(1, "build"), job(2, "test"), job(3, "build")];
        jobs[0].started_at_ms = Some(9000);
        assert_eq!(victim(&jobs), Some(1));
        jobs[0].started_at_ms = Some(500);
        assert_eq!(victim(&jobs), Some(3));
    }

    #[test]
    fn a_build_running_alone_is_never_stopped() {
        assert_eq!(victim(&[job(1, "build")]), None);
        for state in ["queued", "preparing", "starting", "quarantined", "finished"] {
            let mut other = job(2, "build");
            other.state = state.into();
            assert_eq!(victim(&[job(1, "build"), other]), None, "{state}");
        }
        let mut cached = job(2, "test");
        cached.fast = crate::protocol::FastLane::Admitted;
        assert_eq!(victim(&[job(1, "build"), cached]), None);
    }

    #[test]
    fn each_build_goes_back_once_so_every_build_ends() {
        let mut jobs: Vec<_> = (1..=4).map(|sequence| job(sequence, "build")).collect();
        let mut stopped = Vec::new();
        while let Some(sequence) = victim(&jobs) {
            stopped.push(sequence);
            let job = jobs
                .iter_mut()
                .find(|job| job.sequence == sequence)
                .unwrap();
            // The worst case: it is admitted again at once.
            job.sent_back = SentBack::Done(shortage());
            job.started_at_ms = Some(1_000_000 + sequence);
        }
        assert_eq!(stopped, [4, 3, 2, 1]);
    }

    #[test]
    fn only_managed_builds_and_tests_of_a_guardian_that_can_return_are_stopped() {
        let base = job(1, "build");
        let spared = |change: fn(&mut Job)| {
            let mut newest = job(2, "build");
            change(&mut newest);
            victim(&[base.clone(), newest]) != Some(2)
        };
        assert!(!spared(|_| {}));
        assert!(spared(|job| job.request.command = "run".into()));
        assert!(spared(|job| job.request.command = "exec".into()));
        assert!(spared(|job| job.request.command = "query".into()));
        assert!(spared(|job| job.request.budget.exclusive = true));
        assert!(spared(|job| job.progress = None));
        assert!(spared(|job| job.progress = Some(Default::default())));
        assert!(spared(|job| job.cancel = true));
    }
}
