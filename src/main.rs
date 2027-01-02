use anyhow::{Context, Result, bail};
use bazelqueue::{
    config::{Config, Paths},
    coordinator, install, platform,
    protocol::Event,
    runner,
    scheduler::Pressure,
    summary,
};
use clap::{Parser, Subcommand};
use std::{ffi::OsString, os::unix::process::ExitStatusExt, path::PathBuf};

#[derive(Parser)]
#[command(
    version,
    about = "Queue Bazel invocations until machine capacity is available"
)]
struct Cli {
    #[command(subcommand)]
    command: Control,
}
#[derive(Subcommand)]
enum Control {
    Exec {
        /// Queue priority for this build: high, normal or low. Overrides BAZELQUEUE_PRIORITY.
        #[arg(long)]
        priority: Option<bazelqueue::protocol::Priority>,
        #[arg(last = true, required = true)]
        arguments: Vec<OsString>,
    },
    Status {
        #[arg(long)]
        json: bool,
    },
    Watch,
    /// Block until a request ends, print its summary and exit with its status.
    Wait {
        /// Request id from the `queued`/`started` notice; defaults to the newest build of this workspace.
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    Cancel {
        id: String,
    },
    Drain,
    Resume,
    Doctor,
    Package {
        #[command(subcommand)]
        command: PackageCommand,
    },
    Setup {
        #[arg(long)]
        backend: Option<PathBuf>,
        #[arg(long)]
        bin_dir: Option<PathBuf>,
        #[arg(long)]
        replace: bool,
        #[arg(long)]
        migrate: bool,
        #[arg(long = "dry-run", alias = "preview")]
        preview: bool,
    },
    #[command(alias = "undo")]
    Uninstall,
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    Daemon {
        #[command(subcommand)]
        command: DaemonCommand,
    },
}
#[derive(Subcommand)]
enum ConfigCommand {
    Show,
}
#[derive(Subcommand)]
enum DaemonCommand {
    Run,
}
#[derive(Subcommand)]
enum PackageCommand {
    Formula {
        #[arg(long)]
        archive: PathBuf,
        #[arg(long)]
        release_version: String,
        #[arg(long)]
        output: PathBuf,
    },
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Err(error) = entry().await {
        eprintln!("bazelqueue: {error:#}");
        std::process::exit(125);
    }
}

async fn entry() -> Result<()> {
    let mut args = std::env::args_os();
    let name = PathBuf::from(args.next().unwrap_or_default());
    let rest: Vec<_> = args.collect();
    if rest.first().is_some_and(|arg| arg == "_executor") {
        use std::os::unix::process::CommandExt;
        use tokio::io::AsyncReadExt;
        let mut control = tokio::net::UnixStream::from_std(platform::control_socket()?)?;
        let mut permit = [0_u8; 1];
        control
            .read_exact(&mut permit)
            .await
            .context("guardian disappeared before execution was authorized")?;
        if permit != *b"G" {
            bail!("invalid execution permit");
        }
        drop(control);
        let mut command =
            std::process::Command::new(rest.get(1).context("executor backend missing")?);
        command.args(rest.get(3..).context("executor arguments missing")?);
        return Err(command.exec().into());
    }
    if name
        .file_name()
        .is_some_and(|name| name == "bazel" || name == "bazelisk")
    {
        let paths = Paths::discover()?;
        let config = Config::load(&paths)?;
        let backend = if name.file_name().is_some_and(|name| name == "bazel") {
            config.bazel_backend.clone().unwrap_or(config.backend)
        } else {
            config.backend
        };
        exit(runner::frontend(backend, rest, false, None).await?);
    }
    if rest.first().is_some_and(|arg| arg == "_guardian") {
        let backend = PathBuf::from(rest.get(1).context("guardian backend is missing")?);
        let generic = rest.get(2).is_some_and(|arg| arg == "generic");
        exit(
            runner::guardian(
                backend,
                rest.get(4..)
                    .context("guardian arguments are missing")?
                    .to_vec(),
                generic,
            )
            .await?,
        );
    }
    let cli = Cli::parse();
    let paths = Paths::discover()?;
    match cli.command {
        Control::Exec {
            priority,
            arguments,
        } => {
            let mut args = arguments.into_iter();
            let backend = PathBuf::from(args.next().context("backend is required")?);
            let generic = !backend
                .file_name()
                .is_some_and(|name| name == "bazel" || name == "bazelisk");
            exit(runner::frontend(backend, args.collect(), generic, priority).await?);
        }
        Control::Daemon {
            command: DaemonCommand::Run,
        } => coordinator::run(paths).await?,
        Control::Status { json } => {
            show(coordinator::control(&paths, "status", None).await?, json)?
        }
        Control::Watch => loop {
            show(coordinator::control(&paths, "status", None).await?, false)?;
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        },
        Control::Wait { id, json } => {
            let summary = runner::wait(&paths, id, &std::env::current_dir()?).await?;
            if json {
                println!("{}", serde_json::to_string(&summary)?);
            } else {
                let location = summary::location(&paths, &summary.id)?;
                for line in summary.lines(location.exists().then_some(location.as_path())) {
                    println!("{line}");
                }
            }
            std::process::exit(summary.exit_code);
        }
        Control::Cancel { id } => {
            coordinator::control(&paths, "cancel", Some(id)).await?;
        }
        Control::Drain => {
            coordinator::control(&paths, "drain", None).await?;
        }
        Control::Resume => {
            coordinator::control(&paths, "resume", None).await?;
        }
        Control::Config {
            command: ConfigCommand::Show,
        } => {
            let config = Config::load(&paths)?;
            print!("{}", toml::to_string_pretty(&config)?);
            if let Some(unknown) = config.unknown_settings() {
                println!("# {unknown}");
            }
            if config.action_memory_mib.is_none() {
                println!(
                    "# action_memory_mib = {} follows memory_capacity_mib (two thirds) while unset",
                    config.action_memory_mib()
                );
            }
        }
        Control::Setup {
            backend,
            bin_dir,
            replace,
            migrate,
            preview,
        } => install::setup(&paths, backend, bin_dir, replace, migrate, preview).await?,
        Control::Uninstall => install::uninstall(&paths).await?,
        Control::Doctor => install::doctor(&paths).await?,
        Control::Package {
            command:
                PackageCommand::Formula {
                    archive,
                    release_version,
                    output,
                },
        } => {
            use sha2::{Digest, Sha256};
            let numeric = release_version.split('-').next().unwrap_or_default();
            if numeric.split('.').count() != 3
                || !numeric
                    .split('.')
                    .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
                || !release_version
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'+'))
            {
                bail!("invalid release version");
            }
            let checksum = format!("{:x}", Sha256::digest(std::fs::read(archive)?));
            let formula = include_str!("../packaging/homebrew/bazelqueue.rb.in")
                .replace("__VERSION__", &release_version)
                .replace("__CHECKSUM__", &checksum);
            std::fs::write(output, formula)?;
        }
    }
    Ok(())
}
fn exit(status: std::process::ExitStatus) -> ! {
    if let Some(signal) = status.signal() {
        platform::signal_exit(signal);
    }
    std::process::exit(status.code().unwrap_or(125))
}
fn show(event: Event, json: bool) -> Result<()> {
    let Event::Snapshot { snapshot } = event else {
        bail!("coordinator returned no snapshot");
    };
    if json {
        println!("{}", serde_json::to_string(&snapshot)?);
    } else {
        println!(
            "Coordinator {} | bazelqueue {} | pressure {}{} | up to {} CPU per build | {}",
            snapshot.daemon.pid,
            coordinator::describe_version(&snapshot),
            snapshot.pressure,
            if snapshot.held {
                " | holding new builds"
            } else if snapshot.resources.as_ref().is_some_and(|resources| {
                resources.limit.map(|limit| limit.mode()) == Some(Pressure::Alone)
            }) {
                " | one build at a time"
            } else if snapshot.resources.as_ref().is_some_and(|resources| {
                resources.limit.map(|limit| limit.mode()) == Some(Pressure::Full)
            }) {
                " | no more builds for now"
            } else {
                ""
            },
            snapshot.cpu_capacity,
            if snapshot.drained {
                "draining"
            } else {
                "accepting"
            }
        );
        if let Some(skew) = coordinator::skew(&snapshot) {
            println!("warning: {skew}");
        }
        if let Some(resources) = &snapshot.resources {
            println!(
                "Memory available {} MiB, {} MiB more by compressing | swap used {} MiB, growth {} MiB/min | swap in/out {}/{} MiB/min | disk free {} MiB | {}",
                resources
                    .sample
                    .available_mib
                    .map_or("unknown".into(), |value| value.to_string()),
                resources
                    .sample
                    .compressible_mib
                    .map_or("unknown".into(), |value| value.to_string()),
                resources
                    .sample
                    .swap_used_mib
                    .map_or("unknown".into(), |value| value.to_string()),
                resources
                    .swap_growth_mib_per_min
                    .map_or("unknown".into(), |rate| format!("{rate:.1}")),
                resources
                    .swap_in_mib_per_min
                    .map_or("unknown".into(), |rate| format!("{rate:.1}")),
                resources
                    .swap_out_mib_per_min
                    .map_or("unknown".into(), |rate| format!("{rate:.1}")),
                resources
                    .sample
                    .disk_free_mib
                    .map_or("unknown".into(), |value| value.to_string()),
                resources.reason.as_deref().unwrap_or("full admission")
            );
        }
        for hour in &snapshot.utilization {
            let observed = hour.observed_ms.max(1) as f64;
            let cpu = if hour.host_cpu_observed_ms == 0 {
                "unknown".into()
            } else {
                format!(
                    "{:.1}%",
                    hour.host_cpu_percent_ms / hour.host_cpu_observed_ms as f64
                )
            };
            println!(
                "{:02}:00 UTC | observed {:.1}s/3600s | busy {:.1}% | reserved memory {:.1}% | host CPU {}",
                hour.start_unix_ms / 3_600_000 % 24,
                observed / 1000.0,
                hour.busy_ms as f64 * 100.0 / observed,
                hour.reserved_memory_percent_ms / observed,
                cpu
            );
        }
        if let Some(day) = bazelqueue::utilization::Day::of(&snapshot.utilization).describe() {
            println!("{day}");
        }
        println!(
            "Closed {} orphaned build processes since the coordinator started",
            snapshot.reaped
        );
        for job in snapshot.jobs.iter().filter(|job| !job.terminal()) {
            let reservation = if job.holds_fast_capacity() {
                format!(
                    "{} CPU {} MiB fast lane",
                    job.request.budget.cpu, job.request.budget.memory_mib
                )
            } else if job.metered() {
                format!(
                    "{} CPU {} MiB",
                    job.request.budget.cpu, job.request.budget.memory_mib
                )
            } else {
                "unmetered".to_owned()
            };
            println!(
                "{} {} {} {} {}{}{}{}{}",
                job.request.id,
                job.state,
                job.request.command,
                reservation,
                job.request.lane,
                job.request.priority.as_suffix(),
                job.reason
                    .as_ref()
                    .map(|reason| format!(" | {reason}"))
                    .unwrap_or_default(),
                job.sent_back
                    .describe()
                    .map(|sent_back| format!(" | {sent_back}"))
                    .unwrap_or_default(),
                job.wait
                    .as_ref()
                    .filter(|_| job.state == "queued")
                    .map(|wait| format!(" | waiting ({}): {}", wait.kind.describe(), wait.reason))
                    .unwrap_or_default()
            );
        }
        for job in snapshot
            .jobs
            .iter()
            .rev()
            .filter(|job| job.terminal() && job.code.is_some_and(|code| code != 0))
            .take(10)
        {
            println!(
                "{} failed {} exit={} {} | {}",
                job.request.id,
                job.request.command,
                job.code.unwrap_or(125),
                job.request.lane,
                job.reason.as_deref().unwrap_or("backend failed")
            );
        }
    }
    Ok(())
}
