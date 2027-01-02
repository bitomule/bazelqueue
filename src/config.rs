#![forbid(unsafe_code)]
use crate::{
    platform,
    protocol::{Admission, Budget},
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    path::{Path, PathBuf},
};

/// A Bazel server peaked at 0.7-0.9 GiB during an up-to-date check.
const SERVER_MEMORY_MIB: u64 = 1536;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub backend: PathBuf,
    pub bazel_backend: Option<PathBuf>,
    pub cpu_capacity: u32,
    pub memory_capacity_mib: u64,
    pub jobs: u32,
    /// Bazel's local action memory; unset, it follows `memory_capacity_mib`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_memory_mib: Option<u64>,
    /// Most memory that has to be free for a build to start, however large it usually
    /// grows; unset or 0, a quarter of `memory_capacity_mib`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_slot_mib: Option<u64>,
    pub worker_instances: u32,
    pub managed: bool,
    pub memory_safety_mib: u64,
    /// Count what macOS can still free by compressing before its warning level.
    pub count_compressible_memory: bool,
    pub disk_safety_mib: u64,
    /// Up-to-date checks and the runs they admit at once; 0 turns the fast lane off.
    pub fast_lane_slots: u32,
    /// Minutes without Bazel output, events or CPU before a job is cut; 0 turns detection off.
    pub stall_minutes: u32,
    /// Size above which `daemon.log` moves to `daemon.log.1`.
    pub log_limit_bytes: u64,
    pub hooks: Vec<Hook>,
    /// Settings this version does not know: they change nothing and are never written back.
    #[serde(flatten, skip_serializing)]
    pub unknown: toml::Table,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hook {
    pub program: PathBuf,
    #[serde(default)]
    pub arguments: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get() as u32);
        let cpu = cores.saturating_sub(1).max(1);
        let memory = platform::total_memory_mib().unwrap_or(8192);
        let budget = memory.saturating_sub(1024.max(memory / 20)).max(256);
        Self {
            backend: PathBuf::from("/opt/homebrew/opt/bazelisk/bin/bazelisk"),
            bazel_backend: None,
            cpu_capacity: cpu,
            memory_capacity_mib: budget,
            jobs: 64,
            action_memory_mib: None,
            memory_slot_mib: None,
            worker_instances: 2,
            managed: true,
            memory_safety_mib: 1024,
            count_compressible_memory: true,
            disk_safety_mib: 10240,
            fast_lane_slots: 2,
            stall_minutes: 10,
            log_limit_bytes: 8 << 20,
            hooks: Vec::new(),
            unknown: toml::Table::new(),
        }
    }
}

impl Config {
    pub fn load(paths: &Paths) -> Result<Self> {
        match fs::read_to_string(&paths.config) {
            Ok(text) => Self::parse(&text, Self::default().memory_capacity_mib, &paths.config),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.into()),
        }
    }
    /// Reads a configuration file. Setup and `config show` used to write the
    /// action memory derived from this machine's default capacity; that value
    /// is taken as unset, so it keeps following `memory_capacity_mib`.
    pub fn parse(text: &str, machine_capacity_mib: u64, file: &Path) -> Result<Self> {
        let mut config: Self = toml::from_str(text).context("invalid bazelqueue configuration")?;
        if config.action_memory_mib.is_some_and(|action| {
            action == derived_action_memory(machine_capacity_mib)
                || action == derived_action_memory(config.memory_capacity_mib)
        }) {
            config.action_memory_mib = None;
        }
        if let Some(problem) = config.action_memory_problem() {
            bail!("{problem} in {}", file.display());
        }
        config.validate()?;
        Ok(config)
    }
    pub fn unknown_settings(&self) -> Option<String> {
        (!self.unknown.is_empty()).then(|| {
            let names: Vec<_> = self.unknown.keys().map(String::as_str).collect();
            format!("unknown settings ignored: {}", names.join(", "))
        })
    }
    pub fn action_memory_mib(&self) -> u64 {
        self.action_memory_mib
            .unwrap_or_else(|| derived_action_memory(self.memory_capacity_mib))
    }
    /// Never below what a Bazel server alone needs.
    pub fn memory_slot(&self) -> u64 {
        self.memory_slot_mib
            .filter(|slot| *slot > 0)
            .unwrap_or(self.memory_capacity_mib / 4)
            .max(SERVER_MEMORY_MIB)
            .min(self.memory_capacity_mib)
    }
    fn action_memory_problem(&self) -> Option<String> {
        let action = self.action_memory_mib?;
        if action == 0 {
            return Some("action_memory_mib = 0 must be positive; delete the line so it follows memory_capacity_mib".into());
        }
        (action > self.memory_capacity_mib).then(|| {
            format!(
                "action_memory_mib = {action} does not fit memory_capacity_mib = {capacity}: set action_memory_mib to at most {capacity}, or to {derived} (two thirds, the default), or delete the line so it follows memory_capacity_mib",
                capacity = self.memory_capacity_mib,
                derived = derived_action_memory(self.memory_capacity_mib),
            )
        })
    }
    pub fn validate(&self) -> Result<()> {
        if !self.backend.is_absolute()
            || self
                .bazel_backend
                .as_ref()
                .is_some_and(|path| !path.is_absolute())
        {
            bail!("backend paths must be absolute so execution cannot search the intercepted PATH");
        }
        if self.cpu_capacity == 0
            || self.memory_capacity_mib < 256
            || !(1..=5000).contains(&self.jobs)
            || self.worker_instances == 0
            || self.memory_safety_mib == 0
            || self.disk_safety_mib == 0
            || self.log_limit_bytes == 0
        {
            bail!("resource capacities must be positive");
        }
        if let Some(problem) = self.action_memory_problem() {
            bail!("{problem}");
        }
        Ok(())
    }
    pub fn stall_window_ms(&self) -> u64 {
        u64::from(self.stall_minutes) * 60_000
    }
    /// Every build may use all the CPUs: macOS divides them among the builds that run,
    /// again each instant, which a share fixed at the start cannot do.
    pub fn budget(&self, managed: bool) -> Budget {
        Budget {
            cpu: self.cpu_capacity,
            memory_mib: self.memory_slot(),
            exclusive: !managed,
            estimate: None,
        }
    }
    /// Unmetered requests carry a nominal budget: admission never sums it.
    pub fn request_budget(&self, admission: Admission, managed: bool) -> Budget {
        match admission {
            Admission::Metered => self.budget(managed),
            Admission::Immediate | Admission::Maintenance => Budget {
                cpu: 1,
                memory_mib: 256,
                exclusive: false,
                estimate: None,
            },
        }
    }
    /// A Bazel server analysing or running cached work.
    pub fn fast_budget(&self) -> Budget {
        Budget {
            cpu: self.cpu_capacity,
            memory_mib: SERVER_MEMORY_MIB.min(self.memory_capacity_mib),
            exclusive: false,
            estimate: None,
        }
    }
    pub fn save(&self, paths: &Paths) -> Result<()> {
        self.validate()?;
        platform::atomic_write(&paths.config, toml::to_string_pretty(self)?.as_bytes())
    }
}

fn derived_action_memory(capacity_mib: u64) -> u64 {
    (capacity_mib * 2 / 3).max(256).min(capacity_mib)
}

#[derive(Clone, Debug)]
pub struct Paths {
    pub root: PathBuf,
    pub config: PathBuf,
    pub socket: PathBuf,
    pub database: PathBuf,
}

impl Paths {
    pub fn discover() -> Result<Self> {
        let root = if let Some(root) = env::var_os("BAZELQUEUE_HOME") {
            PathBuf::from(root)
        } else {
            PathBuf::from(env::var_os("HOME").context("HOME is not set")?)
                .join(".local/state/bazelqueue")
        };
        platform::private_directory(&root)?;
        let socket = env::var_os("BAZELQUEUE_SOCKET")
            .map_or_else(|| root.join("control.sock"), PathBuf::from);
        if socket.as_os_str().len() > 100 {
            bail!(
                "the control socket path is too long for a Unix socket; shorten BAZELQUEUE_HOME (under 85 bytes) or set BAZELQUEUE_SOCKET to a shorter path"
            );
        }
        Ok(Self {
            config: root.join("config.toml"),
            database: root.join("queue.sqlite3"),
            socket,
            root,
        })
    }
    pub fn lease(&self, id: &str) -> Result<PathBuf> {
        if id.is_empty()
            || id.len() > 80
            || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            bail!("invalid request identity");
        }
        let directory = self.root.join("leases");
        platform::private_directory(&directory)?;
        Ok(directory.join(id))
    }
}

pub fn workspace(cwd: &Path) -> PathBuf {
    for directory in cwd.ancestors() {
        if ["MODULE.bazel", "WORKSPACE", "WORKSPACE.bazel"]
            .iter()
            .any(|file| directory.join(file).exists())
        {
            return directory.to_owned();
        }
    }
    cwd.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_slot_of_zero_or_unset_is_a_quarter_and_never_less_than_a_server() {
        let slot = |memory_capacity_mib, memory_slot_mib| {
            Config {
                memory_capacity_mib,
                memory_slot_mib,
                ..Config::default()
            }
            .memory_slot()
        };
        assert_eq!(slot(11_264, None), 2816);
        assert_eq!(slot(11_264, Some(0)), 2816);
        assert_eq!(slot(11_264, Some(4000)), 4000);
        assert_eq!(slot(11_264, Some(100)), 1536);
        assert_eq!(slot(4096, None), 1536);
        assert_eq!(slot(1024, None), 1024);
    }
    #[test]
    fn a_configuration_of_an_older_version_loads_and_names_what_it_ignores() {
        let text = "cpu_capacity = 7\nmemory_capacity_mib = 9216\nmax_builds = 2\nconstrained_divisor = 4\nswap_thrashing_mib_per_min = 64\nlegacy = []\n";
        let config = Config::parse(text, 9216, Path::new("config.toml")).unwrap();
        assert_eq!(config.cpu_capacity, 7);
        assert_eq!(
            config.unknown_settings().unwrap(),
            "unknown settings ignored: constrained_divisor, legacy, max_builds, swap_thrashing_mib_per_min"
        );
        let saved = toml::to_string_pretty(&config).unwrap();
        let rewritten = Config::parse(&saved, 9216, Path::new("config.toml")).unwrap();
        assert_eq!(rewritten.unknown_settings(), None);
        assert_eq!(rewritten.cpu_capacity, 7);
    }
    #[test]
    fn a_setting_of_the_wrong_type_is_rejected_by_name() {
        let error = Config::parse("jobs = \"many\"\n", 9216, Path::new("config.toml")).unwrap_err();
        assert!(format!("{error:#}").contains("jobs"), "{error:#}");
    }
    #[test]
    fn jobs_stay_within_what_bazel_accepts() {
        assert_eq!(Config::default().jobs, 64);
        for (jobs, valid) in [(0, false), (1, true), (5000, true), (5001, false)] {
            assert_eq!(
                Config {
                    jobs,
                    ..Config::default()
                }
                .validate()
                .is_ok(),
                valid
            );
        }
    }
    #[test]
    fn relative_backend_paths_are_rejected() {
        assert!(
            Config {
                backend: "bazel".into(),
                ..Config::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            Config {
                bazel_backend: Some("bazel".into()),
                ..Config::default()
            }
            .validate()
            .is_err()
        );
    }
}
