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

/// Peak resident memory of Alondra's Bazel server during an up-to-date check was 0.7-0.9 GiB.
const FAST_LANE_MEMORY_MIB: u64 = 1536;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub backend: PathBuf,
    pub bazel_backend: Option<PathBuf>,
    pub cpu_capacity: u32,
    pub memory_capacity_mib: u64,
    pub max_builds: usize,
    pub jobs: u32,
    /// Bazel's local action memory; unset, it follows `memory_capacity_mib`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_memory_mib: Option<u64>,
    /// Memory a build starts with when what it usually peaks at is not free; unset, a
    /// quarter of `memory_capacity_mib`. 0 makes it wait for its whole peak.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_slot_mib: Option<u64>,
    pub worker_instances: u32,
    pub managed: bool,
    pub constrained_divisor: u32,
    pub memory_safety_mib: u64,
    /// Count what macOS can still free by compressing before its warning level.
    pub count_compressible_memory: bool,
    pub swap_thrashing_mib_per_min: u64,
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
            max_builds: 2.min(cpu as usize).min((budget / 256) as usize),
            jobs: 64,
            action_memory_mib: None,
            memory_slot_mib: None,
            worker_instances: 2,
            managed: true,
            constrained_divisor: 4,
            memory_safety_mib: 1024,
            count_compressible_memory: true,
            swap_thrashing_mib_per_min: 64,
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
    pub fn memory_slot(&self) -> Option<u64> {
        match self.memory_slot_mib {
            Some(0) => None,
            Some(slot) => Some(slot),
            None => Some(self.memory_capacity_mib / 4),
        }
        .map(|slot| slot.max(FAST_LANE_MEMORY_MIB).min(self.memory_capacity_mib))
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
            || self.max_builds == 0
            || !(1..=5000).contains(&self.jobs)
            || self.worker_instances == 0
            || self.constrained_divisor == 0
            || self.memory_safety_mib == 0
            || self.swap_thrashing_mib_per_min == 0
            || self.disk_safety_mib == 0
            || self.log_limit_bytes == 0
        {
            bail!("resource capacities and concurrency must be positive");
        }
        if self.max_builds > usize::try_from(self.cpu_capacity)?
            || self.max_builds as u64 > self.memory_capacity_mib / 256
        {
            bail!("concurrency must fit positive CPU and at least 256 MiB per invocation");
        }
        if let Some(problem) = self.action_memory_problem() {
            bail!("{problem}");
        }
        Ok(())
    }
    pub fn stall_window_ms(&self) -> u64 {
        u64::from(self.stall_minutes) * 60_000
    }
    pub fn budget(&self, managed: bool) -> Budget {
        Budget {
            cpu: if managed {
                (self.cpu_capacity / self.max_builds as u32).max(1)
            } else {
                self.cpu_capacity
            },
            memory_mib: if managed {
                self.memory_capacity_mib / self.max_builds as u64
            } else {
                self.memory_capacity_mib
            },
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
    /// A single smaller invocation during critical pressure or active swap thrashing.
    pub fn constrained_budget(&self) -> Budget {
        Budget {
            cpu: (self.cpu_capacity / self.constrained_divisor).max(1),
            memory_mib: (self.memory_capacity_mib / u64::from(self.constrained_divisor))
                .max(1024)
                .min(self.memory_capacity_mib),
            exclusive: false,
            estimate: None,
        }
    }
    /// CPU overload mostly comes from outside the queue, so waiting frees nothing: the
    /// queue goes on at half size. Memory is not what is short, so it stays whole.
    pub fn overload_budget(&self) -> Budget {
        Budget {
            cpu: self.cpu_capacity.div_ceil(2).max(self.fast_budget().cpu),
            memory_mib: self.memory_capacity_mib,
            exclusive: false,
            estimate: None,
        }
    }
    /// A Bazel server analysing or running cached work. Its CPU matches the worker
    /// count of an ordinary run, so the check never restarts the persistent workers.
    pub fn fast_budget(&self) -> Budget {
        Budget {
            cpu: self.worker_instances.min(self.cpu_capacity).max(1),
            memory_mib: FAST_LANE_MEMORY_MIB.min(self.memory_capacity_mib),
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
    fn uneven_cpu_capacity_admits_every_configured_share() {
        let config = Config {
            cpu_capacity: 11,
            max_builds: 2,
            ..Config::default()
        };
        assert_eq!(config.budget(true).cpu, 5);
        assert!(config.budget(true).cpu * 2 <= config.cpu_capacity);
        assert_eq!(config.budget(false).cpu, 11);
    }
    #[test]
    fn constrained_budget_is_a_quarter_with_floors() {
        let config = Config {
            cpu_capacity: 8,
            memory_capacity_mib: 9216,
            ..Config::default()
        };
        assert_eq!(
            config.constrained_budget(),
            Budget {
                cpu: 2,
                memory_mib: 2304,
                exclusive: false,
                estimate: None,
            }
        );
        let small = Config {
            cpu_capacity: 2,
            memory_capacity_mib: 768,
            action_memory_mib: Some(512),
            ..Config::default()
        };
        assert_eq!(small.constrained_budget().cpu, 1);
        assert_eq!(small.constrained_budget().memory_mib, 768);
        assert!(
            Config {
                constrained_divisor: 0,
                ..Config::default()
            }
            .validate()
            .is_err()
        );
    }
    #[test]
    fn a_configuration_of_an_older_version_loads_and_names_what_it_ignores() {
        let text = "cpu_capacity = 7\nmemory_capacity_mib = 9216\nmax_builds = 2\nlegacy = []\npressure_recovery_samples = 3\n";
        let config = Config::parse(text, 9216, Path::new("config.toml")).unwrap();
        assert_eq!(config.cpu_capacity, 7);
        assert_eq!(
            config.unknown_settings().unwrap(),
            "unknown settings ignored: legacy, pressure_recovery_samples"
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
    fn unsafe_backend_names_and_zero_share_configurations_are_rejected() {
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
        assert!(
            Config {
                max_builds: usize::MAX,
                ..Config::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            Config {
                cpu_capacity: 2048,
                memory_capacity_mib: 1024,
                action_memory_mib: Some(512),
                max_builds: 1025,
                ..Config::default()
            }
            .validate()
            .is_err()
        );
    }
}
