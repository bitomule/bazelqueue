#![forbid(unsafe_code)]
//! Sizes a build or test from the memory earlier runs of the same invocation used, so a
//! small one starts where a large one would not fit.
use crate::{
    bazel::Invocation,
    config::Config,
    platform,
    protocol::{self, Admission, Budget, Estimate},
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

const SAMPLES: usize = 3;
const KEYS: usize = 512;
const HEADROOM: f64 = 1.25;
const MINIMUM_MEMORY_MIB: u64 = 512;
/// A target whose latest runs all finished this fast is expected to stay cheap.
const CHEAP_WALL_SECONDS: f64 = 20.0;
const CHEAP_RUNS: usize = 2;

#[derive(Default, Serialize, Deserialize)]
struct History {
    entries: BTreeMap<String, Entry>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    /// Unused: a guardian of 0.1.24 or older still running cannot read the file without it.
    #[serde(default)]
    cores: Vec<f64>,
    /// Peak footprint of each run; resident-size samples of older versions are dropped.
    #[serde(default, rename = "footprint_mib")]
    memory_mib: Vec<u64>,
    #[serde(default)]
    wall_seconds: Vec<f64>,
    updated: u64,
}

/// What earlier runs of an invocation used, oldest first.
#[derive(Default, Debug, PartialEq)]
pub struct Usage {
    pub memory_mib: Vec<u64>,
    /// Whether `memory_mib` holds this invocation's own runs, not its repository's.
    pub own_memory: bool,
    /// Wall time of the same invocation's latest runs; never borrowed from related keys.
    pub wall_seconds: Vec<f64>,
}

impl Usage {
    pub fn walls(wall_seconds: &[f64]) -> Self {
        Self {
            wall_seconds: wall_seconds.to_vec(),
            ..Self::default()
        }
    }

    /// Whether the latest runs of this exact invocation all finished in seconds.
    pub fn predicts_cheap(&self) -> bool {
        self.wall_seconds.len() >= CHEAP_RUNS
            && self
                .wall_seconds
                .iter()
                .rev()
                .take(CHEAP_RUNS)
                .all(|wall| *wall <= CHEAP_WALL_SECONDS)
    }
}

/// Flags that change what a run reports or which tests in its targets run,
/// but barely what it costs.
const VALUED: [&str; 7] = [
    "--test_filter",
    "--test_arg",
    "--test_output",
    "--test_env",
    "--runs_per_test",
    "--build_event_json_file",
    "--execution_log_json_file",
];
const SWITCHES: [&str; 2] = ["--nocache_test_results", "--cache_test_results"];
const FAMILY_RUNS: usize = 9;

/// Worktrees of one repository share a key: they build the same targets
/// against the same caches.
pub fn key(invocation: &Invocation, workspace: &Path) -> String {
    let start = invocation.command_index.map_or(0, |index| index + 1);
    let mut key = format!(
        "{}\0{}",
        repository(workspace),
        invocation.command.as_deref().unwrap_or("unknown")
    );
    let mut skip_value = false;
    for arg in &invocation.args[start..] {
        let text = arg.to_string_lossy();
        if std::mem::take(&mut skip_value) {
            continue;
        }
        let (name, value) = match text.split_once('=') {
            Some((name, _)) => (name, true),
            None => (text.as_ref(), false),
        };
        if VALUED.contains(&name) {
            skip_value = !value;
            continue;
        }
        if SWITCHES.contains(&name) {
            continue;
        }
        key.push('\0');
        key.push_str(&text);
    }
    key
}

fn family(key: &str) -> &str {
    match key.match_indices('\0').nth(1) {
        Some((end, _)) => &key[..end],
        None => key,
    }
}

fn repository(workspace: &Path) -> String {
    for directory in workspace.ancestors() {
        let git = directory.join(".git");
        let common = if git.is_dir() {
            git
        } else if let Ok(text) = std::fs::read_to_string(&git)
            && let Some(target) = text.trim().strip_prefix("gitdir:")
        {
            let target = directory.join(target.trim());
            match target.parent() {
                Some(worktrees)
                    if worktrees
                        .file_name()
                        .is_some_and(|name| name == "worktrees") =>
                {
                    worktrees.parent().unwrap_or(worktrees).to_owned()
                }
                _ => target,
            }
        } else {
            continue;
        };
        let inside = workspace.strip_prefix(directory).unwrap_or(workspace);
        return common.join(inside).to_string_lossy().into_owned();
    }
    workspace.to_string_lossy().into_owned()
}

fn keep_latest<T>(samples: &mut Vec<T>) {
    let excess = samples.len().saturating_sub(SAMPLES);
    samples.drain(..excess);
}

fn median(mut values: Vec<f64>) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    Some(if values.len().is_multiple_of(2) {
        (values[middle - 1] + values[middle]) / 2.0
    } else {
        values[middle]
    })
}

/// The first run of a test pays for compiling and fetching, which later runs
/// of the same key do not.
fn warm<T: Copy>(command: Option<&str>, samples: &[T]) -> Vec<T> {
    if command == Some("test") && samples.len() > 1 {
        samples[1..].to_vec()
    } else {
        samples.to_vec()
    }
}

pub fn budget(config: &Config, invocation: &Invocation, usage: &Usage) -> Option<Budget> {
    if !invocation.managed || protocol::admission(invocation.queue_command()) != Admission::Metered
    {
        return None;
    }
    let command = invocation.command.as_deref();
    let peaks = warm(command, &usage.memory_mib);
    let typical = median(peaks.into_iter().map(|mib| mib as f64).collect())?;
    let memory_mib = ((typical * HEADROOM).ceil() as u64).max(MINIMUM_MEMORY_MIB);
    Some(Budget {
        memory_mib: memory_mib.min(config.start_memory_mib()),
        estimate: Some(Estimate {
            cpu: config.cpu_capacity,
            memory_mib,
            measured_memory: usage.own_memory,
        }),
        ..config.budget(true)
    })
}

/// The runs of this exact key, or else the median of the latest runs of the
/// same command in the same repository.
pub fn lookup(root: &Path, key: &str) -> Usage {
    let mut history = load(root);
    let mut wall_seconds = Vec::new();
    if let Some(entry) = history.entries.remove(key) {
        if !entry.memory_mib.is_empty() {
            return Usage {
                own_memory: true,
                memory_mib: entry.memory_mib,
                wall_seconds: entry.wall_seconds,
            };
        }
        wall_seconds = entry.wall_seconds;
    }
    let wanted = family(key);
    let mut related: Vec<&Entry> = history
        .entries
        .iter()
        .filter(|(other, _)| family(other) == wanted)
        .map(|(_, entry)| entry)
        .collect();
    related.sort_by_key(|entry| std::cmp::Reverse(entry.updated));
    related.truncate(FAMILY_RUNS);
    let memory_mib = median(
        related
            .iter()
            .filter_map(|entry| entry.memory_mib.last().map(|mib| *mib as f64))
            .collect(),
    );
    Usage {
        memory_mib: memory_mib.into_iter().map(|mib| mib as u64).collect(),
        own_memory: false,
        wall_seconds,
    }
}

pub fn record(root: &Path, key: &str, memory_mib: u64) -> Result<()> {
    update(root, key, |entry| {
        entry.memory_mib.push(memory_mib);
        keep_latest(&mut entry.memory_mib);
    })
}

/// Wall time is kept for every run, including those in the fast lane whose memory
/// says nothing about what a full build would need.
pub fn record_wall(root: &Path, key: &str, wall_seconds: f64) -> Result<()> {
    update(root, key, |entry| {
        entry.wall_seconds.push(wall_seconds);
        keep_latest(&mut entry.wall_seconds);
    })
}

fn update(root: &Path, key: &str, change: impl FnOnce(&mut Entry)) -> Result<()> {
    platform::private_directory(root)?;
    let _lock = platform::wait_lock(&root.join("estimates.lock"))?;
    let mut history = load(root);
    let updated = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let entry = history.entries.entry(key.to_owned()).or_insert(Entry {
        cores: Vec::new(),
        memory_mib: Vec::new(),
        wall_seconds: Vec::new(),
        updated,
    });
    change(entry);
    entry.updated = updated;
    while history.entries.len() > KEYS {
        let oldest = history
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.updated)
            .map(|(key, _)| key.clone())
            .expect("history is not empty");
        history.entries.remove(&oldest);
    }
    platform::atomic_write(&root.join("estimates.json"), &serde_json::to_vec(&history)?)
}

fn load(root: &Path) -> History {
    std::fs::read(root.join("estimates.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn config() -> Config {
        Config {
            cpu_capacity: 8,
            memory_capacity_mib: 9216,
            ..Config::default()
        }
    }
    fn invocation(args: &[&str], workspace: &Path) -> Invocation {
        crate::bazel::inspect(
            args.iter().map(OsString::from).collect(),
            workspace,
            &config(),
        )
    }
    fn workspace(root: &Path) -> std::path::PathBuf {
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(root.join("MODULE.bazel"), "").unwrap();
        std::fs::write(root.join(".bazelversion"), "8.4.2").unwrap();
        root.to_owned()
    }

    #[test]
    fn direct_jobs_limits_do_not_claim_one_action_uses_one_cpu() {
        let root = tempfile::tempdir().unwrap();
        let workspace = workspace(root.path());
        let config = Config {
            cpu_capacity: 6,
            memory_capacity_mib: 8192,
            ..config()
        };
        for flags in [
            vec!["--jobs=1"],
            vec!["--jobs", "1"],
            vec!["-j=1"],
            vec!["-j", "1"],
        ] {
            let mut args = vec!["test"];
            args.extend(flags);
            args.push("//crates/alondra:alondra_test");
            let test = invocation(&args, &workspace);
            assert!(test.managed);
            let reserved = budget(&config, &test, &Usage::default())
                .unwrap_or_else(|| config.request_budget(Admission::Metered, test.managed));
            assert_eq!((reserved.cpu, reserved.memory_mib), (6, 1536));
            let policy = crate::bazel::arguments(&test, &reserved, &config, None);
            let policy = policy[0].to_string_lossy();
            assert!(policy.contains("flag_name:'jobs' set_value {flag_value:'1'"));
            assert!(policy.contains("flag_value:'cpu=6'"));
        }
    }

    #[test]
    fn worktrees_of_one_repository_share_history_and_targets_do_not() {
        let root = tempfile::tempdir().unwrap();
        let main = workspace(&root.path().join("repo"));
        std::fs::create_dir_all(main.join(".git/worktrees/feature")).unwrap();
        let worktree = workspace(&main.join(".claude/worktrees/feature"));
        std::fs::write(
            worktree.join(".git"),
            format!(
                "gitdir: {}\n",
                main.join(".git/worktrees/feature").display()
            ),
        )
        .unwrap();
        let in_main = key(&invocation(&["test", "//:unit"], &main), &main);
        let in_worktree = key(
            &invocation(
                &["test", "--build_event_json_file=/tmp/x.json", "//:unit"],
                &worktree,
            ),
            &worktree,
        );
        assert_eq!(in_main, in_worktree);
        assert_ne!(
            in_main,
            key(&invocation(&["test", "//:other"], &main), &main)
        );
        assert_ne!(
            in_main,
            key(&invocation(&["build", "//:unit"], &main), &main)
        );

        let state = root.path().join("state");
        for peak in [400, 600, 800, 1000] {
            record(&state, &in_main, peak).unwrap();
        }
        assert_eq!(
            lookup(&state, &in_worktree).memory_mib,
            vec![600, 800, 1000]
        );
        assert!(lookup(&state, "unknown").memory_mib.is_empty());
    }

    #[test]
    fn runs_that_differ_only_in_cheap_flags_share_an_estimate() {
        let root = tempfile::tempdir().unwrap();
        let workspace = workspace(&root.path().join("w"));
        let filtered = key(
            &invocation(
                &[
                    "test",
                    "//:unit",
                    "--test_filter=Fast",
                    "--test_output=errors",
                ],
                &workspace,
            ),
            &workspace,
        );
        let other_filter = key(
            &invocation(
                &[
                    "test",
                    "--test_filter",
                    "Slow",
                    "//:unit",
                    "--test_arg=--verbose",
                    "--runs_per_test=3",
                    "--nocache_test_results",
                ],
                &workspace,
            ),
            &workspace,
        );
        assert_eq!(filtered, other_filter);
        assert_ne!(
            filtered,
            key(
                &invocation(&["test", "//:unit", "--config=release"], &workspace),
                &workspace
            )
        );

        let state = root.path().join("state");
        record(&state, &filtered, 900).unwrap();
        assert_eq!(lookup(&state, &other_filter).memory_mib, vec![900]);
    }

    #[test]
    fn a_new_run_is_sized_by_the_median_of_its_repository() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = workspace(&root.path().join("elsewhere"));
        let workspace = workspace(&root.path().join("w"));
        let state = root.path().join("state");
        for (target, peak) in [("//:a", 1000), ("//:b", 1400), ("//:c", 5000)] {
            let test = invocation(&["test", target], &workspace);
            record(&state, &key(&test, &workspace), peak).unwrap();
        }
        let build = invocation(&["build", "//:a"], &workspace);
        record(&state, &key(&build, &workspace), 8000).unwrap();
        let foreign = invocation(&["test", "//:a"], &elsewhere);
        record(&state, &key(&foreign, &elsewhere), 8000).unwrap();

        let new = invocation(&["test", "//:new"], &workspace);
        let history = lookup(&state, &key(&new, &workspace));
        assert_eq!(history.memory_mib, vec![1400]);
        let estimated = budget(&config(), &new, &history).unwrap();
        assert_eq!((estimated.cpu, estimated.memory_mib), (8, 1536));
        let estimate = estimated.estimate.unwrap();
        assert_eq!(
            (estimate.memory_mib, estimate.measured_memory),
            (1750, false)
        );

        let unseen = invocation(&["test", "//:new"], &root.path().join("unseen"));
        assert!(
            lookup(&state, &key(&unseen, &root.path().join("unseen")))
                .memory_mib
                .is_empty()
        );
    }

    #[test]
    fn without_any_history_there_is_no_estimate() {
        let root = tempfile::tempdir().unwrap();
        let workspace = workspace(&root.path().join("w"));
        let test = invocation(&["test", "//:unit"], &workspace);
        let history = lookup(&root.path().join("state"), &key(&test, &workspace));
        assert!(history.memory_mib.is_empty());
        assert!(budget(&config(), &test, &history).is_none());
    }

    #[test]
    fn history_written_with_the_old_keys_still_loads() {
        let root = tempfile::tempdir().unwrap();
        let workspace = workspace(&root.path().join("w"));
        let state = root.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let repository = repository(&workspace);
        let old = serde_json::json!({"entries": {
            format!("{repository}\0test\0//:unit\0--test_filter=Fast"):
                {"cores": [2.0, 4.0], "updated": 1},
        }});
        std::fs::write(state.join("estimates.json"), old.to_string()).unwrap();

        let test = invocation(&["test", "//:unit", "--test_filter=Fast"], &workspace);
        let key = key(&test, &workspace);
        assert!(lookup(&state, &key).memory_mib.is_empty());
        record(&state, &key, 900).unwrap();
        assert_eq!(lookup(&state, &key).memory_mib, vec![900]);
    }

    #[test]
    fn a_guardian_of_an_older_version_still_reads_the_file() {
        #[derive(Deserialize)]
        struct OldEntry {
            cores: Vec<f64>,
            updated: u64,
        }
        let root = tempfile::tempdir().unwrap();
        record(root.path(), "key", 900).unwrap();
        let bytes = std::fs::read(root.path().join("estimates.json")).unwrap();
        let file: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let entry: OldEntry = serde_json::from_value(file["entries"]["key"].clone()).unwrap();
        assert!(entry.cores.is_empty() && entry.updated > 0);
    }

    #[test]
    fn only_the_latest_runs_decide_whether_a_target_is_cheap() {
        assert!(!Usage::default().predicts_cheap());
        assert!(!Usage::walls(&[2.0]).predicts_cheap());
        assert!(Usage::walls(&[2.0, 3.0]).predicts_cheap());
        assert!(Usage::walls(&[300.0, 2.0, 3.0]).predicts_cheap());
        assert!(!Usage::walls(&[2.0, 300.0, 3.0]).predicts_cheap());
        assert!(!Usage::walls(&[2.0, 3.0, 40.0]).predicts_cheap());
    }

    #[test]
    fn wall_time_is_kept_per_key_without_replacing_the_memory_of_the_family() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let workspace = workspace(&root.path().join("w"));
        let unit = key(&invocation(&["test", "//:unit"], &workspace), &workspace);
        let other = key(&invocation(&["test", "//:other"], &workspace), &workspace);
        record(&state, &other, 4000).unwrap();
        for wall in [2.0, 3.0, 4.0, 5.0] {
            record_wall(&state, &unit, wall).unwrap();
        }
        let usage = lookup(&state, &unit);
        assert_eq!(usage.wall_seconds, vec![3.0, 4.0, 5.0]);
        assert_eq!(usage.memory_mib, vec![4000]);
        assert!(usage.predicts_cheap());
        assert!(lookup(&state, &other).wall_seconds.is_empty());
    }

    #[test]
    fn a_target_reserves_its_own_measured_peak_and_forgets_resident_samples() {
        let root = tempfile::tempdir().unwrap();
        let workspace = workspace(&root.path().join("w"));
        let state = root.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let build = invocation(&["build", "//:app"], &workspace);
        let own = key(&build, &workspace);
        let old = serde_json::json!({"entries": {
            own.clone(): {"cores": [4.0], "memory_mib": [14], "updated": 1},
        }});
        std::fs::write(state.join("estimates.json"), old.to_string()).unwrap();
        let config = config();
        assert!(budget(&config, &build, &lookup(&state, &own)).is_none());

        record(&state, &own, 1600).unwrap();
        let measured = budget(&config, &build, &lookup(&state, &own)).unwrap();
        assert_eq!(measured.memory_mib, 1536);
        let estimate = measured.estimate.unwrap();
        assert_eq!(
            (estimate.memory_mib, estimate.measured_memory),
            (2000, true)
        );

        let other = invocation(&["build", "//:other"], &workspace);
        let borrowed = lookup(&state, &key(&other, &workspace));
        assert_eq!(borrowed.memory_mib, vec![1600]);
        assert!(
            !budget(&config, &other, &borrowed)
                .unwrap()
                .estimate
                .unwrap()
                .measured_memory
        );
    }

    #[test]
    fn a_test_is_sized_by_its_warm_runs() {
        let root = tempfile::tempdir().unwrap();
        let workspace = workspace(root.path());
        let sized = |command, peaks: &[u64]| {
            let usage = Usage {
                memory_mib: peaks.to_vec(),
                ..Usage::default()
            };
            budget(
                &config(),
                &invocation(&[command, "//:unit"], &workspace),
                &usage,
            )
            .unwrap()
        };
        assert_eq!(sized("test", &[9000, 1000, 1200]).memory_mib, 1375);
        assert_eq!(sized("build", &[9000, 1000, 1200]).memory_mib, 1500);
        let cold_only = sized("test", &[9000]);
        assert_eq!(cold_only.memory_mib, config().start_memory_mib());
        assert_eq!(cold_only.estimate.unwrap().memory_mib, 11_250);
        assert_eq!(cold_only.cpu, 8);
    }
}
