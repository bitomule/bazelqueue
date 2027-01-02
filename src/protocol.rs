#![forbid(unsafe_code)]
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::{platform::Identity, stall::Stall};
use std::{
    collections::BTreeMap,
    io,
    path::PathBuf,
    pin::Pin,
    task::{Context as TaskContext, Poll},
};
pub struct Framed<R> {
    inner: R,
    buffer: Vec<u8>,
    length: Option<usize>,
}
impl<R> Framed<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            buffer: Vec::new(),
            length: None,
        }
    }
}
impl<R: AsyncWrite + Unpin> AsyncWrite for Framed<R> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, bytes)
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

pub const PROTOCOL: u32 = 1;
pub const MAX_FRAME: usize = 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Budget {
    pub cpu: u32,
    pub memory_mib: u64,
    pub exclusive: bool,
    /// What earlier runs of the same invocation measured; such a request shares
    /// the machine by CPU and memory instead of taking a whole `max_builds` slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimate: Option<Estimate>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Estimate {
    pub cpu: u32,
    pub memory_mib: u64,
    /// The memory comes from this invocation's own measured peaks, so nothing
    /// measured elsewhere in its output base raises it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub measured_memory: bool,
}

/// Who goes first when the queue has a free slot. Declaration order is queue order.
#[derive(
    Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    High,
    #[default]
    Normal,
    Low,
}

impl Priority {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Normal => "normal",
            Self::Low => "low",
        }
    }
}

impl Priority {
    /// Shown in `status` only when it differs from the default.
    pub fn as_suffix(self) -> String {
        match self {
            Self::Normal => String::new(),
            other => format!(" priority={}", other.as_str()),
        }
    }
}

impl std::str::FromStr for Priority {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "high" => Ok(Self::High),
            "normal" => Ok(Self::Normal),
            "low" => Ok(Self::Low),
            other => Err(format!(
                "unknown priority `{other}`; expected high, normal or low"
            )),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Request {
    pub id: String,
    pub owner: Identity,
    pub lane: String,
    pub command: String,
    pub budget: Budget,
    pub prepared: bool,
    pub workspace: String,
    /// The guardian can ask Bazel whether this build or test is already up to date.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fast_lane: bool,
    /// The same invocation's latest runs finished in seconds, so it runs in a
    /// fast-lane slot without a separate up-to-date check.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub predicted_cheap: bool,
    #[serde(default)]
    pub priority: Priority,
    /// A generous guess at how long this invocation runs, from its own latest runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicted_wall_ms: Option<u64>,
}

/// How a request is admitted. Only metered requests consume build capacity; the
/// others are bounded by Bazel's own server lock, not by the machine-wide queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    /// Read-only or utility commands: admitted at once.
    Immediate,
    /// Output-base maintenance: waits only for its own workspace and lane.
    Maintenance,
    Metered,
}

pub fn admission(command: &str) -> Admission {
    match command {
        "info"
        | "query"
        | "cquery"
        | "aquery"
        | "help"
        | "version"
        | "canonicalize-flags"
        | "analyze-profile"
        | "dump"
        | "license"
        | "mod graph"
        | "mod deps"
        | "mod path"
        | "mod all_paths"
        | "mod explain"
        | "mod show_repo"
        | "mod show_extension"
        | "mod dump_repo_mapping" => Admission::Immediate,
        "clean" | "shutdown" => Admission::Maintenance,
        _ => Admission::Metered,
    }
}

impl Request {
    pub fn admission(&self) -> Admission {
        admission(&self.command)
    }
    pub fn shares_lane(&self, other: &Request) -> bool {
        self.lane == other.lane || self.workspace == other.workspace
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct NativeServer {
    pub identity: Identity,
    pub output_base: String,
    pub workspace: String,
    pub version: String,
}

/// Where a guardian's backend reports progress. A guardian that sends this
/// understands `Event::Stalled`; older ones are only judged once they die.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Progress {
    pub events: Option<PathBuf>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Message {
    Hello {
        protocol: u32,
    },
    Register {
        request: Request,
    },
    Prepared {
        lane: String,
        server: Option<NativeServer>,
        budget: Budget,
        /// Whether Bazel's up-to-date check passed; only a fast-lane check sets it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        up_to_date: Option<bool>,
    },
    Defer,
    Running {
        child: Identity,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        progress: Option<Progress>,
    },
    Preparing {
        child: Identity,
    },
    RunPhase {
        child: Identity,
    },
    Finish {
        code: i32,
        stopped: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Control {
        operation: String,
        id: Option<String>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Job {
    pub sequence: u64,
    pub request: Request,
    pub state: String,
    pub child: Option<Identity>,
    pub server: Option<NativeServer>,
    pub code: Option<i32>,
    pub cancel: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retiring_server: Option<Identity>,
    #[serde(default, skip_serializing_if = "FastLane::is_unchecked")]
    pub fast: FastLane,
    /// How many later jobs started ahead of this one while it did not fit.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub passed: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<Progress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stall: Option<Stall>,
    /// Unix milliseconds at which the request entered the queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_at_ms: Option<u64>,
    /// Unix milliseconds at which the queue last granted this job its capacity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    /// Where a queued job stands and what holds it, as the queue last judged it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<Wait>,
    /// Milliseconds this job spent queued, by what held it.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "waited"
    )]
    pub waited_ms: BTreeMap<WaitKind, u64>,
}

/// What holds a queued job, for programs; `Wait::reason` is the same fact for people.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum WaitKind {
    Draining,
    Maintenance,
    MemoryHeld,
    ReducedAdmission,
    CpuOverload,
    WorkspaceBusy,
    WaitingForMemory,
    DoesNotFit,
    Reserved,
    LargeBuild,
    Disk,
    /// Also what a wait recorded by another version, of a kind unknown here, reads as.
    #[serde(other)]
    Capacity,
}

/// Sums the kinds that read as the same one, which a plain map would overwrite.
pub fn waited<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<WaitKind, u64>, D::Error> {
    use serde::de::IntoDeserializer;
    let mut waited = BTreeMap::new();
    for (name, ms) in BTreeMap::<String, u64>::deserialize(deserializer)? {
        *waited
            .entry(WaitKind::deserialize(name.into_deserializer())?)
            .or_default() += ms;
    }
    Ok(waited)
}

impl WaitKind {
    pub fn describe(self) -> &'static str {
        match self {
            Self::Draining => "queue draining",
            Self::Maintenance => "maintenance",
            Self::MemoryHeld => "memory held",
            Self::ReducedAdmission => "reduced admission",
            Self::CpuOverload => "CPU overload",
            Self::WorkspaceBusy => "workspace busy",
            Self::WaitingForMemory => "waiting for free memory",
            Self::Capacity => "reserved capacity",
            Self::DoesNotFit => "does not fit",
            Self::Reserved => "reserved",
            Self::LargeBuild => "another large build",
            Self::Disk => "disk space",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Wait {
    pub position: usize,
    pub kind: WaitKind,
    pub reason: String,
    /// Unix milliseconds since which `kind` has held the job.
    #[serde(default)]
    pub since_ms: u64,
}

fn is_zero(count: &u32) -> bool {
    *count == 0
}

/// A fast-lane request is checked once, in a slot outside the build capacity.
/// An up-to-date one keeps that slot to run; any other keeps its queue position.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FastLane {
    #[default]
    Unchecked,
    Checking {
        queued: Budget,
    },
    Admitted,
    Declined,
}

impl FastLane {
    pub fn is_unchecked(&self) -> bool {
        *self == FastLane::Unchecked
    }
}

impl Job {
    /// Judges what holds the job now (None once it leaves the queue) and moves
    /// the time the previous reason held it into `waited_ms`. Returns whether
    /// anything to persist changed.
    pub fn judge_wait(&mut self, next: Option<Wait>, now_ms: u64) -> bool {
        let previous = self.wait.take();
        let kept = previous
            .as_ref()
            .zip(next.as_ref())
            .is_some_and(|(previous, next)| previous.kind == next.kind);
        if let Some(previous) = previous.as_ref().filter(|_| !kept) {
            *self.waited_ms.entry(previous.kind).or_default() +=
                now_ms.saturating_sub(previous.since_ms);
        }
        self.wait = next.map(|wait| Wait {
            since_ms: match &previous {
                Some(previous) if kept => previous.since_ms,
                _ => now_ms,
            },
            ..wait
        });
        self.wait != previous
    }
    pub fn holds_capacity(&self) -> bool {
        matches!(
            self.state.as_str(),
            "preparing" | "starting" | "running" | "quarantined"
        )
    }
    pub fn metered(&self) -> bool {
        self.request.admission() == Admission::Metered
    }
    /// Metered work in a fast-lane slot: its memory counts, its CPU is outside the build capacity.
    pub fn holds_fast_capacity(&self) -> bool {
        self.holds_capacity() && matches!(self.fast, FastLane::Checking { .. } | FastLane::Admitted)
    }
    pub fn holds_metered_capacity(&self) -> bool {
        self.holds_capacity() && self.metered()
    }
    pub fn holds_build_capacity(&self) -> bool {
        self.holds_metered_capacity() && !self.holds_fast_capacity()
    }
    pub fn terminal(&self) -> bool {
        matches!(self.state.as_str(), "finished" | "cancelled")
    }
    /// Metered Bazel work whose server can be judged for lack of progress.
    pub fn watched(&self) -> bool {
        self.metered()
            && match self.state.as_str() {
                "running" => self.progress.is_some(),
                "quarantined" => self.request.command != "exec",
                _ => false,
            }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub daemon: Identity,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub executable: Option<std::path::PathBuf>,
    pub drained: bool,
    pub pressure: String,
    #[serde(default)]
    pub constrained: Option<Budget>,
    #[serde(default)]
    pub held: bool,
    pub cpu_capacity: u32,
    pub memory_capacity_mib: u64,
    #[serde(default)]
    pub resources: Option<Box<crate::resources::Signals>>,
    #[serde(default)]
    pub utilization: Vec<crate::utilization::Hour>,
    #[serde(default)]
    pub reaped: u64,
    pub jobs: Vec<Job>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Hello {
        protocol: u32,
    },
    Queued {
        position: usize,
        reason: String,
    },
    Prepare,
    /// Prepare, then ask Bazel, within this fast-lane budget, whether the
    /// invocation has anything to execute.
    Check {
        budget: Budget,
    },
    Grant {
        budget: Budget,
    },
    Resume {
        state: String,
    },
    Cancel,
    /// Cut the backend and report the job as a time failure.
    Stalled {
        stall: Stall,
    },
    Ack,
    Owned {
        child: Identity,
        state: String,
    },
    Snapshot {
        snapshot: Snapshot,
    },
    Error {
        message: String,
    },
}

pub async fn send<W: AsyncWrite + Unpin, T: Serialize>(writer: &mut W, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > MAX_FRAME {
        bail!("control frame is too large");
    }
    writer.write_u32(bytes.len() as u32).await?;
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn receive<R: AsyncRead + Unpin, T: DeserializeOwned>(
    reader: &mut Framed<R>,
) -> Result<T> {
    loop {
        if reader.length.is_none() && reader.buffer.len() >= 4 {
            let length = u32::from_be_bytes(reader.buffer[..4].try_into()?) as usize;
            if length > MAX_FRAME {
                bail!("control frame exceeds limit");
            }
            reader.buffer.drain(..4);
            reader.length = Some(length);
        }
        if let Some(length) = reader.length
            && reader.buffer.len() >= length
        {
            let result = serde_json::from_slice(&reader.buffer[..length]);
            reader.buffer.drain(..length);
            reader.length = None;
            return Ok(result?);
        }
        let mut chunk = [0_u8; 4096];
        let size = reader
            .inner
            .read(&mut chunk)
            .await
            .context("control connection closed")?;
        if size == 0 {
            bail!("control connection closed");
        }
        reader.buffer.extend_from_slice(&chunk[..size]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_job_keeps_how_long_each_reason_held_it() {
        let request = serde_json::json!({
            "sequence":1,"state":"queued","child":null,"server":null,"code":null,"cancel":false,
            "request":{"id":"1","owner":{"pid":1,"birth":"b"},"lane":"l","workspace":"w",
            "command":"test","prepared":true,"budget":{"cpu":1,"memory_mib":256,"exclusive":false}}
        });
        let mut job: Job = serde_json::from_value(request).unwrap();
        let held = |kind, position| {
            Some(Wait {
                position,
                kind,
                reason: kind.describe().into(),
                since_ms: 0,
            })
        };
        assert!(job.judge_wait(held(WaitKind::WaitingForMemory, 2), 1_000));
        assert!(!job.judge_wait(held(WaitKind::WaitingForMemory, 2), 4_000));
        assert!(job.judge_wait(held(WaitKind::WaitingForMemory, 1), 6_000));
        assert!(job.judge_wait(held(WaitKind::ReducedAdmission, 1), 9_000));
        assert!(job.judge_wait(None, 10_000));
        assert!(!job.judge_wait(None, 20_000));
        assert_eq!(
            job.waited_ms,
            [
                (WaitKind::WaitingForMemory, 8_000),
                (WaitKind::ReducedAdmission, 1_000)
            ]
            .into()
        );
        let restored: Job = serde_json::from_str(&serde_json::to_string(&job).unwrap()).unwrap();
        assert_eq!(restored.waited_ms, job.waited_ms);
        assert_eq!(job.started_at_ms, None);
        assert_eq!(job.request.predicted_wall_ms, None);
    }
    #[test]
    fn waits_of_an_unknown_kind_from_another_version_keep_their_time() {
        let job: Job = serde_json::from_value(serde_json::json!({
            "sequence":1,"state":"queued","child":null,"server":null,"code":null,"cancel":false,
            "request":{"id":"1","owner":{"pid":1,"birth":"b"},"lane":"l","workspace":"w",
            "command":"test","prepared":true,"budget":{"cpu":1,"memory_mib":256,"exclusive":false}},
            "wait":{"position":1,"kind":"legacy_draining","reason":"r","since_ms":5},
            "waited_ms":{"capacity":100,"disk":7,"legacy_draining":20}
        }))
        .unwrap();
        assert_eq!(job.wait.unwrap().kind, WaitKind::Capacity);
        assert_eq!(
            job.waited_ms,
            [(WaitKind::Capacity, 120), (WaitKind::Disk, 7)].into()
        );
    }
    #[test]
    fn requests_without_a_priority_are_normal_and_priorities_round_trip() {
        let request = serde_json::json!({
            "id":"1","owner":{"pid":1,"birth":"b"},"lane":"l","workspace":"w",
            "command":"test","prepared":true,"budget":{"cpu":1,"memory_mib":256,"exclusive":false}
        });
        let older: Request = serde_json::from_value(request.clone()).unwrap();
        assert_eq!(older.priority, Priority::Normal);
        let mut newer = older;
        newer.priority = Priority::High;
        let decoded: Request =
            serde_json::from_str(&serde_json::to_string(&newer).unwrap()).unwrap();
        assert_eq!(decoded.priority, Priority::High);
        assert_eq!(serde_json::to_value(&newer).unwrap()["priority"], "high");
        assert_eq!("LOW".parse::<Priority>(), Ok(Priority::Low));
        assert!("urgent".parse::<Priority>().is_err());
    }

    #[test]
    fn snapshots_from_coordinators_without_a_version_still_decode() {
        let snapshot: Snapshot = serde_json::from_str(
            r#"{"daemon":{"pid":7,"birth":"b"},"drained":true,"pressure":"normal","cpu_capacity":1,"memory_capacity_mib":1024,"jobs":[]}"#,
        )
        .unwrap();
        assert_eq!(snapshot.version, "");
        assert_eq!(snapshot.executable, None);
    }

    #[test]
    fn only_guardians_that_declare_progress_are_cut_while_they_run() {
        let older: Message =
            serde_json::from_str(r#"{"type":"running","child":{"pid":7,"birth":"b"}}"#).unwrap();
        assert!(matches!(older, Message::Running { progress: None, .. }));
        let mut job: Job = serde_json::from_value(serde_json::json!({
            "sequence":1,"state":"running","child":null,"code":null,"cancel":false,
            "server":{"identity":{"pid":2,"birth":"b"},"output_base":"o","workspace":"w","version":"8.4.2"},
            "request":{"id":"1","owner":{"pid":1,"birth":"b"},"lane":"l","workspace":"w",
                "command":"test","prepared":true,"budget":{"cpu":1,"memory_mib":256,"exclusive":false}}
        }))
        .unwrap();
        assert!(!job.watched());
        job.progress = Some(Progress::default());
        assert!(job.watched());
        job.state = "quarantined".into();
        job.progress = None;
        assert!(job.watched());
        job.request.command = "exec".into();
        assert!(!job.watched());
        job.request.command = "query".into();
        assert!(!job.watched());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn selected_reads_retain_partial_headers_and_bodies() {
        for cut in [2, 7] {
            let (mut writer, reader) = tokio::io::duplex(256);
            let mut reader = Framed::new(reader);
            let bytes = serde_json::to_vec(&Event::Ack).unwrap();
            let mut frame = (bytes.len() as u32).to_be_bytes().to_vec();
            frame.extend(bytes);
            writer.write_all(&frame[..cut]).await.unwrap();
            tokio::select! {biased; result=receive::<_,Event>(&mut reader)=>panic!("incomplete frame unexpectedly completed: {result:?}"),_=async {}=>{}}
            writer.write_all(&frame[cut..]).await.unwrap();
            assert!(matches!(
                receive::<_, Event>(&mut reader).await.unwrap(),
                Event::Ack
            ));
        }
    }
}
