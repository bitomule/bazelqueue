<p align="center">
  <img src="docs/assets/banner.svg" alt="bazelqueue — Your builds can wait. A shared Bazel queue for agents and worktrees." width="1280">
</p>

<p align="center">
  <a href="https://github.com/bitomule/bazelqueue/actions/workflows/ci.yml"><img src="https://github.com/bitomule/bazelqueue/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/bitomule/bazelqueue/releases"><img src="https://img.shields.io/github/v/release/bitomule/bazelqueue?color=35b996" alt="Latest release"></a>
  <a href="https://github.com/bitomule/homebrew-tap/blob/master/Formula/bazelqueue.rb"><img src="https://img.shields.io/badge/Homebrew-bitomule%2Ftap-d9a15b?logo=homebrew&amp;logoColor=white" alt="Install with Homebrew"></a>
  <img src="https://img.shields.io/badge/macOS-Apple_Silicon-8297b0?logo=apple&amp;logoColor=white" alt="macOS Apple Silicon">
</p>

# bazelqueue

**Keep calling `bazel`. Let the queue decide when it can start.**

Calls from agents and terminals share one queue per user. When CPU or memory
capacity is occupied, the caller sees its position and waits. Once admitted,
the real Bazel command runs with its arguments, terminal, stdin and stdout.
Its exit code or signal goes back to the caller.

One Rust executable, approximately **5 MiB**, with SQLite linked in. End users
need Bazel/Bazelisk; Rust and Python are development dependencies.

[Install](#install) · [Agents](#using-it-from-an-agent) · [Queue controls](#queue-controls) · [Configure](#configure) · [Compatibility](#compatibility) · [Documentation](#documentation)

## Install

```sh
brew install bitomule/tap/bazelqueue
bazelqueue setup
```

Open a new terminal and check that both names resolve to `~/.local/bin`:

```sh
command -v bazel bazelisk
```

Then use the commands already in your workflow:

```sh
bazel build //...
bazelisk test //... --test_output=errors
bazel run //tools:dev -- --port 8080
```

If a fresh login shell still selects Homebrew's backend first, run
`bazelqueue setup` from that shell to install its reversible PATH integration.

<details>
<summary>Custom backend or installation from source</summary>

```sh
make release
./target/release/bazelqueue setup --backend /absolute/path/to/real/bazelisk
```

Use an absolute backend path that does not resolve back to a queue shim.

</details>

## What waiting looks like

An illustrative call from an agent while other builds occupy the memory:

```text
$ bazelisk test //app:all 2> build.log
bazelqueue: queued 4242-1792672532967253000 at position 2 (waiting: needs 2816 MiB of free memory to start)
bazelqueue: this call exits when the build ends and then prints a `bazelqueue: finished` summary with each failure and its log; wait for it instead of polling status, pgrep or the log
bazelqueue: started 4242-1792672532967253000 after 3m12s in queue
INFO: …Bazel's own output…
bazelqueue: finished 4242-1792672532967253000 exit=3 TESTS_FAILED queued=3m12s ran=1m05s failed=1
bazelqueue: FAILED //app:unit_tests FAILED log=/…/testlogs/app/unit_tests/test.log
bazelqueue: summary ~/.local/state/bazelqueue/runs/4242-1792672532967253000.json
```

Queue notices and the summary go to **stderr**, so stdout remains available for
scripts and pipes. The calling agent stays attached to the command while it
waits. In a terminal, every position change is shown as it happens.

![Queue flow: callers wait for free memory, then real Bazel runs and returns its original result.](docs/assets/queue-flow.svg)

| Situation | Queue behavior |
|---|---|
| Several agents use different worktrees | A call starts when the Mac has free memory for it now. One that fits may pass one that does not, at most four times; same-server calls of the same priority keep FIFO order. |
| A build is more urgent than the queue ahead of it | Give it `BAZELQUEUE_PRIORITY=high` (or `bazelqueue exec --priority high -- ...`). In the queue, higher priority goes first and arrival order breaks ties; it takes the next free slot but never cuts a running build, and the memory and disk limits apply to it like to any other call. `low` waits behind `normal` and `high`, with no aging. |
| A call only reads (`query`, `cquery`, `aquery`, `info`, `mod graph` and the other `mod` query types) | It starts at once. `mod tidy` rewrites MODULE.bazel and queues like a build. |
| A build or test has nothing to rebuild | Bazel's own up-to-date check runs in a small fast-lane slot; if it passes, the call starts at once instead of waiting behind other builds. |
| The machine runs short | New builds wait for memory; running ones go on. Critical memory pressure or low disk space admit a build only with nothing else of the queue running. A disk almost full or a sensor without data hold new builds. A busy CPU and swap hold nothing: macOS shares the CPU, and the Mac's free memory already says whether there is room. |
| The Mac runs out of memory anyway | When macOS stays at critical pressure for ten of the last fifteen seconds, or swaps heavily both ways for a minute, the build or test that entered last is stopped and goes back to its place in the queue. Its call keeps waiting, runs the same command again and exits with the final result. It happens at most once to each call, and never to a build running alone, to `run` or to `exec`. [How it works](#when-memory-runs-out). |
| The caller disappears | Its owned backend is cancelled. Capacity is retained until completion or verified recovery. |
| A dead build leaves processes behind | Once a minute the coordinator ends processes that have no parent and were built in, or are running an action of, a Bazel output base with no live server, even if that folder was deleted. An orphaned action ends with everything below it. `bazelqueue status` says how many it ended. |
| A build stops progressing | With no Bazel events, output or CPU for `stall_minutes`, the call exits with 124 (`TIMEOUT`) and its hung server is killed. A slow test keeps running: Bazel's progress lines count as output. |
| The coordinator restarts | Guardians reconnect without submitting the command a second time. |
| `bazel run` finishes compiling | The target runs through Bazel's generated script, on every Bazel version and with any flags. Compilation capacity is released, so the target's own builds queue like any other; the target's process footprint remains tracked. |

Running builds never lose their reservation because a timer expired. Uncertain
native work stays quarantined while recovery verifies its processes and server.
Idle or terminated work releases its reservation and gets a final exit code and
reason. A recorded orphan server that no longer answers its liveness RPC is
stopped only after identity and ownership checks and a stopped-process check
proves it has no children. A server with children is resumed and keeps its
reservation. Busy servers keep their reservation. Recovery never
retries the build. A stalled server is the one exception to the child check: its
silence, flat CPU and lack of clients are proof, so the server and its process
tree are killed even if its output base was deleted, and the reservation ends
when their exit is observed. [Architecture and recovery](docs/architecture.md).

## Using it from an agent

Waiting builds and long logs are what make an agent expensive: every poll, `tail`
or `grep` re-reads the whole conversation. bazelqueue is built so one call is
enough to learn the result, and it tells the agent so itself: when stderr is not
a terminal, the first notice of a build is followed by one line saying the call
exits when the build ends and prints a summary. No project instructions are
needed for an agent to read it at the moment it would start polling.

- **Run Bazel in the background and wait for the process to exit.** Do not poll
  `bazelqueue status`, `pgrep` or the log in a loop. While queued, a call prints
  one line with its request ID; it prints nothing more until the build starts,
  except when the wait is about the disk: each change of that reason prints a
  `bazelqueue: still queued ID; waiting: ...` line, so a long wait for space is
  not mistaken for a hang.
- **`reason=disk full` means the disk ran out of space,** named in the summary
  with what it has free. Retrying at once fails the same way: free space first.
- **Read only the summary.** The last lines of every build start with
  `bazelqueue: finished` and `bazelqueue: FAILED`: exit code, queue wait, run
  time, and each failed test or target with its `test.log` path. Open a test log
  only for a failure you need to fix; do not read the whole build output.
- **`sent ID back to the queue: the Mac ran out of memory` is not a failure.**
  Bazel prints that it was interrupted just before. The call keeps waiting and
  runs the build again; its exit code is that of the last run. The summary then
  says `sent_back=1 (out of memory) discarded=42.0s`. Do not start it again.
- **Exit 124 with `TIMEOUT` means the build stopped progressing,** not that it
  failed: bazelqueue cut it and killed its Bazel server. The summary's `stall`
  field holds the evidence. Run it again; the next call starts a fresh server.
- **Lost track of a build?** `bazelqueue wait` blocks until the newest build of
  the current workspace ends, prints the same summary and exits with its exit
  code. `bazelqueue wait ID` waits for a specific request; `--json` prints the
  summary as JSON.
- **Unblocking something urgent?** Launch the build with
  `BAZELQUEUE_PRIORITY=high bazel test ...`. A tool that already knows how urgent
  its work is (a task runner, for example) only needs to map that to
  `high`/`normal`/`low` in the environment of the build it starts; bazelqueue
  knows nothing about the tool.
- **Want a file?** Set `BAZELQUEUE_SUMMARY=/path/result.json` for a JSON copy of
  the summary, or read `~/.local/state/bazelqueue/runs/ID.json`.

Failed targets and test logs come from Bazel's Build Event Protocol, which
bazelqueue requests for managed `build`, `test`, `run` and `coverage` calls.
Where it cannot (unsupported Bazel versions, a bazelrc
that sets its own `--build_event_json_file`), the summary still has the exit
code and timings and says `failed=unreported`.

If you also want it in a project's `AGENTS.md` or `CLAUDE.md`:

```markdown
Bazel calls go through bazelqueue and may wait in a queue. Run them in the
background and wait for the process to exit; never poll `bazelqueue status`,
`pgrep` or the log. When it ends, read only the lines starting with
`bazelqueue: finished` / `bazelqueue: FAILED` (for example `grep '^bazelqueue:'
build.log`) and open a listed test log only for a failure you are fixing. If you
lost the process, `bazelqueue wait` blocks until the workspace's newest build
ends and exits with its status.
```

## Queue controls

```sh
bazelqueue watch             # Follow the queue
bazelqueue status --json     # Inspect it from a script or agent
```

| Command | Purpose |
|---|---|
| `bazelqueue status` | Show current requests and waiting reasons. |
| `bazelqueue wait [REQUEST_ID]` | Block until a request ends; print its summary and exit with its status. |
| `bazelqueue cancel REQUEST_ID` | Cancel a queued or owned running request. |
| `bazelqueue drain` | Pause new admissions while current work finishes. |
| `bazelqueue resume` | Reopen admission. |
| `bazelqueue doctor` | Check the backend, telemetry and recovery state. |
| `bazelqueue config show` | Print the effective configuration. |
| `bazelqueue exec [--priority high\|normal\|low] -- /absolute/backend ARGS...` | Queue a backend explicitly without PATH interception. |

`status` marks requests that are not `normal` priority with `priority=high` or
`priority=low`; `status --json` has it in `jobs[].request.priority`.

`status` also shows the ten most recent failed requests, with their exit code
and reason. `status --json` includes those details in the retained job records.
Each queued job there also carries `queued_at_ms` (Unix milliseconds when it
entered the queue) and `wait` with its `position`, a typed `kind` and the
`reason` text for people. `kind` is one of `draining`, `maintenance`,
`memory_held` (critical memory pressure or an unreadable sensor),
`disk` (low, almost full or unreadable disk), `workspace_busy`,
`waiting_for_memory` (the Mac does not have what it needs to start), `reserved`
(it fits, but waits for an earlier job that does not; the reason names that job)
or `capacity` (also how waits recorded by another version, of a
kind this one does not have, are read).
Plain `status` prints the same kind and reason after each queued job:

```text
4242-1 queued test 9 CPU 2816 MiB /src/app | waiting (waiting for free memory): needs 2816 MiB of free memory to start
4243-1 queued test 9 CPU 1500 MiB /src/lib | waiting (reserved): held for 4242-1, which waits for free memory
```
Every job also keeps `waited_ms`: the milliseconds it spent queued under each
`kind`. All of these fields are additive.
Recovered requests with no known result end with exit 125; `bazelqueue wait ID`
reports that failure even if the guardian could not save a summary. Explicit
disk-full evidence is shown as such; an environmental exit code alone is not
treated as proof that the disk was full.

<details>
<summary>Upgrades and removal</summary>

`brew upgrade` only replaces the Homebrew binary; the running coordinator and
the shims keep using the previous retained executable. `bazelqueue setup` is the
upgrade step, and it does not wait for the queue to empty:

```sh
brew upgrade bazelqueue
bazelqueue setup
```

Setup activates the new executable and replaces an older coordinator with one
started from it before resuming the queue. Queued and running requests stay
where they are: their guardians reconnect to the new coordinator, which already
holds the coordinator lock when the old one exits, so a guardian of an older
release cannot bring its own coordinator back. `bazelqueue status` and
`bazelqueue doctor` warn while the running coordinator is a different version
than the command you run.

Each caller uses a retained helper image, so removing an old Homebrew keg does
not remove the executable needed by an active guardian.

Restore the original user shims before removing the formula:

```sh
bazelqueue undo
brew uninstall bazelqueue
```

`bazelqueue setup --dry-run` lists every step setup would take without changing
anything; `undo` is the same command as `uninstall`.

Uninstall checks ownership and refuses active requests. It preserves independent
edits to shell profiles. [Installation lifecycle](docs/installation.md).

</details>

## Configure

Private state and configuration live in `~/.local/state/bazelqueue`.

```sh
bazelqueue config show
${EDITOR:-vi} ~/.local/state/bazelqueue/config.toml
```

| Setting | Controls |
|---|---|
| `cpu_capacity` | The most CPUs a build may use. Each one starts with what was idle over the last half minute, and at least a quarter of these. Default: all but one. |
| `memory_capacity_mib` | The memory `action_memory_mib` is derived from. It is not a total that running builds share: the Mac's free memory is. |
| `action_memory_mib` | Memory Bazel may plan local actions against. Unset by default: it follows `memory_capacity_mib` (two thirds of it), so lowering the capacity lowers it too. Set by hand, it must fit `memory_capacity_mib`; when it does not, every command and `bazelqueue doctor` name the value to set and the file. A value equal to what older setups wrote for this Mac counts as unset. |
| `jobs` | The cap on actions Bazel keeps in flight, cache checks included. Default: **64**; `cpu_capacity`, not this, limits what runs locally. |
| `worker_instances` | Worker and multiplex-worker instance caps. |
| `memory_safety_mib` | Free-memory margin, at least 5% of RAM. Default: **1024 MiB**. |
| `count_compressible_memory` | Also count what macOS can free by compressing before its warning level, while the volume it swaps to keeps `disk_safety_mib` free. `false` counts free memory alone. Default: **true**. |
| `disk_safety_mib` | Below this free space on the output base of a build that has one, one build runs at a time; below half of it, new builds wait. The queue state only needs 1024 MiB. Default: **10240 MiB**. |
| `fast_lane_slots` | Up-to-date checks, and the runs they admit, that may proceed outside the build capacity at once. Default: **2**; `0` turns the fast lane off. |
| `log_limit_bytes` | Size above which `daemon.log` moves to `daemon.log.1` (one backup, replaced each time); checked when the coordinator starts and while it runs. Default: **8388608** (8 MiB). |
| `stall_minutes` | Minutes without Bazel events, `command.log` output or CPU before a job is cut as a time failure. Default: **10**; `0` turns detection off. macOS only. Bazel 9 writes no `command.log` by default, so a job there with child processes and a connected client is not cut. |

Settings this version does not know, such as a misspelled one or one an older version
wrote, change nothing: `bazelqueue doctor`, `config show` and `setup` name them, and
`setup` leaves them out of the file it writes.

New configurations leave one CPU free and reserve total RAM minus the safety
margin. Existing values are preserved on upgrade. `max_builds` and
`swap_thrashing_mib_per_min`, from older versions, no longer do anything.

**Cache checks do not wait for CPUs.** Bazel counts every action against
`--jobs`, including the ones it only looks up and downloads from the disk or
remote cache. bazelqueue therefore passes `--jobs` from `jobs` (64 by default)
and limits local work with `--local_resources=cpu=N,memory=M`, from
`cpu_capacity` and `action_memory_mib`. Tests are not capped at two:
`--local_test_jobs=0` lets each test take its CPUs from the same figure, one by
default or N with a `cpu:N` tag. A `--local_test_jobs` given on the command line
is kept, up to `cpu_capacity`.

**Every build may use the whole CPU.** Two builds at once both get `cpu_capacity`
and macOS divides the time between them, so the one left alone speeds up by
itself. A fixed part, chosen at the start, would stay small after the others end.
Bazel's own `--experimental_cpu_load_scheduling` is not used: on macOS it
misreads the CPU. [Measurements](docs/admission-measurements.md#admission-by-the-memory-the-mac-has-now-2-january-2027).

**Stricter limits of a call are kept.** `--jobs=1`, `-j1`, `--local_test_jobs=1`
and worker limits reach Bazel as given. They do not change the memory a build
needs to start: one action can use several CPUs and a lot of memory, and the
server and workers also use it. A call with its own `--local_resources`, or on an
unsupported Bazel version, runs with its arguments unchanged and is admitted like
any other.

**Repeated builds and tests are sized from their last runs.** When a managed
build or test ends, bazelqueue records the peak memory of its Bazel server,
workers, actions and tests. The next run of the same command, targets and flags
in the same repository (any of its worktrees) is expected to need 1.25 times the
median of the last three peaks. Flags that pick tests or shape their output
rather than what gets built (`--test_filter`, `--test_arg`, `--test_output`,
`--test_env`, `--runs_per_test`, `--[no]cache_test_results`,
`--build_event_json_file`, `--execution_log_json_file`) do not count, so runs that
only change them share one history. A run with no history of its own is expected to
need the larger of two figures: 1.25 times the median of the latest nine runs of
the same command in the repository, and the recent peak of its output base.
History lives in `estimates.json` in the state directory.

**Builds with nothing to rebuild skip the queue.** A queued managed `build` or
`test` in a workspace where Bazel already built successfully first asks Bazel
itself, with `--check_up_to_date` or `--check_tests_up_to_date`, whether it would
execute anything, unless earlier work waits in the same workspace. The check
runs with the caller's arguments in a fast-lane slot
of 1536 MiB, ahead of the build queue but within
free memory, and never under critical pressure. Only exit code 0 counts:
the call then starts at once in that slot and prints `bazelqueue: started ID at
once: Bazel reports nothing to rebuild`. Tests Bazel never caches still run. Any other result, a busy server or a 30 second timeout keeps the
call at its queue position, already prepared. Bazel's check only trusts the
workspace's own action cache: results available only in a remote or disk cache
still wait their turn. [Measurements](docs/admission-measurements.md#fast-lane-measurement-5-november-2026).

**Cheap targets skip the check too.** When the last two runs of exactly this
invocation (same repository, command, targets and flags) each finished within 20
seconds, the call runs in the fast-lane slot without asking Bazel first, whatever
the answer would have been. It is never killed
for taking longer; the next run is no longer predicted cheap if it did. A
workspace's live Bazel server, already out of the free memory, does not count
against the slot. The fast lane stays closed under critical memory pressure, low
disk and while draining.
[Measurements](docs/admission-measurements.md#cheap-runs-behind-the-queue-6-december-2026).

**Admission follows what the machine can really give.** Free memory is what macOS
can hand over without compressing or swapping: free pages, file cache and
purgeable pages. To it the queue adds what compressing idle pages would free
before macOS's own warning level, well before it has to swap; `status` shows both.
That part stops counting when the volume macOS swaps to has less than
`disk_safety_mib` free, and `count_compressible_memory = false` leaves it out.
[How it is judged](docs/admission-measurements.md#memory-macos-can-compress-1-january-2027).
Bazel servers, Docker and other apps count because they occupy
it.

**Builds start one after another for as long as the Mac copes.** What a build will
use cannot be known before it runs, so the queue looks instead of guessing. The next
build, large or small, starts when:

1. Over the last minute, the load average was under 6 per CPU, and macOS read under 600
   MiB from swap and wrote under 1200 MiB to it.
2. The last build to start did so 30 seconds ago or more, or has ended. By then what it
   takes shows in the other readings.
3. Its Bazel server (1536 MiB, or its usual peak when that is less) fits in the free
   memory, after the safety margin and what running builds have still to take.

There is no setting for how many that makes: builds at work close the queue and calm
opens it. A build starts with the CPUs the others leave idle then, and keeps them.
[What those figures come from](docs/admission-measurements.md#admission-by-how-the-mac-copes-2-january-2027).

| Signal | New builds and tests |
|---|---|
| Free disk below half of `disk_safety_mib` | Wait |
| Free disk below `disk_safety_mib` | One build, only with nothing else of the queue running |
| A memory or disk sensor without data | Wait |
| Critical memory pressure | One build, only with nothing else of the queue running |
| Load or swap traffic at the figures above | None beside those that run |
| Warning pressure, swap in use | No effect by themselves |

Up-to-date checks go on under load and swap traffic, and wait under the other limits. Most of these signals come
from outside the queue, so waiting for them can last hours: only a full disk or a
blind sensor stops it completely. `status` reports macOS's pressure level in
`pressure`; what holds the queue is in `resources.reason`.

What a build really uses is out of the free memory the next one is judged by,
so the queue closes by itself as builds grow. A build may still outgrow the Mac
after it starts: then nothing else starts beside it.

Running builds are measured by their physical footprint, which Activity Monitor
shows as Memory: their Bazel server and every descendant (workers, compilers,
tests). Unlike resident size, it keeps counting what the compressor or
swap holds and leaves out file pages macOS can drop; on a swapping Mac a Bazel
server measured 84 MiB resident against 905 MiB of footprint. Growth still
promised is what a running build asked for and does not use yet. A live server
needs only what it will still grow. Peaks measured as resident size by older
versions are discarded.

With no build running, one may start whatever the load and the free memory, so that large apps cannot stop the queue for good.
[Method and admission research](docs/admission-measurements.md).

Recovery takes effect on the next safe sample. Existing grants remain unchanged.

### When memory runs out

Admission decides what starts, not how much a running build grows. If macOS runs out
of memory all the same, bazelqueue stops one build before macOS has to kill a process
(macOS only):

- **When.** macOS has been at critical pressure for 10 of the last 15 seconds and still
  is. macOS leaves that level once it has written enough to swap, so staying there means
  that swapping is not keeping up. There are two more cases, both at warning pressure or
  worse: for a whole minute macOS has read from swap and written to it more than 40 MiB a
  second each way, so the builds spend their time waiting for each other's memory; or the
  swap volume has less than 2 GiB free while macOS still writes to it. Warning pressure by
  itself, swapping one way, a short spike and a sensor without data stop nothing.
  [Evidence for the numbers](docs/admission-measurements.md#sending-a-build-back-2-january-2027).
- **Which.** The managed `build` or `test` that entered last, and only while another
  managed build keeps running. Another one is stopped only if readings taken after the
  first has really ended show the same shortage.
- **When it runs again.** Once the Mac has free all the memory the build was using when it
  stopped, not only what a build normally needs to start, or with nothing else of the queue
  running. Until then up to four later calls that fit may go first.
- **What the caller sees.** One line on stderr. The request keeps its place, its priority
  and its ID. Tests that already passed come from Bazel's cache in the second run. Each
  call goes back at most once, so every build ends.
- **Build event files.** A program that follows `--build_event_json_file` reads the
  stopped run's `buildFinished` (exit code 8, `INTERRUPTED`), then the file is emptied
  while the request waits, and then the second run writes it from the beginning. A file
  that got shorter means: start over. `--build_event_binary_file` and
  `--build_event_text_file` are emptied too. If a file is set under a `--config` of a
  `.bazelrc`, bazelqueue cannot tell which one it is, and only Bazel empties it when the
  second run starts.

`status` marks the request while it stops and after it went back; `status --json` has the
readings in `jobs[].sent_back` and the hourly count in `utilization[].sent_back`, and the
`Last 24 h` line adds them up.

`bazelqueue status` and `status --json` show hourly utilization for the latest
24 hours: observed time, time with a build running, reserved memory, and
actual host CPU use. Parallel builds count once in busy time. Percentages use
observed time; partial hours and restart/sampling gaps are not presented as full
hours of idle time. Reserved capacity includes preparation and quarantine; host
CPU includes other applications. Metrics begin with this version and survive
coordinator restarts. A `Last 24 h` line sums those hours: queued time over all
jobs, split by what held them (`queued 42.8 h: waiting for free memory 21.4 h
(50%), workspace is busy 21.0 h (49%), …`), and the measured builds that ended
with their average reservation beside their average peak footprint. In
`status --json` each hour has `waited_ms` by kind, `measured_runs`,
`reserved_mib` and `peak_mib`.

| Environment variable | Use |
|---|---|
| `BAZELQUEUE_HOME` | Select an isolated state namespace. |
| `BAZELQUEUE_SOCKET` | Put the control socket at this path instead of `$BAZELQUEUE_HOME/control.sock`; it must stay under 100 bytes. |
| `BAZELQUEUE_PROGRESS=quiet` | Suppress queue notices (the end-of-run summary stays). |
| `BAZELQUEUE_PROGRESS=verbose` | Print every position change even when stderr is not a terminal. |
| `BAZELQUEUE_SUMMARY` | Also write the end-of-run summary JSON to this path. |
| `BAZELQUEUE_PRIORITY` | `high`, `normal` (default) or `low`: where this call waits in the queue. An unknown value is reported and treated as `normal`. `exec --priority` wins over it. |

## Preflight hooks

A hook is a program the queue runs before it probes Bazel for a request, so something outside the
queue (syncing a bazelrc, checking a cache, choosing where a checkout's output base lives) can
prepare the machine first. Register hooks in the configuration file:

```toml
[[hooks]]
program = "/path/to/script"
arguments = ["--flag", "value"]
```

- Hooks run in the order they are listed, inside the request's own reservation (they never widen
  it). They run one at a time across the whole host, so a hook never has to guard against a peer
  running the same script. A hook's standard output is discarded.
- The queue knows nothing about what a hook does. A hook that fails is reported
  (`preflight hook failed`) and the request continues, so a hook that must stop builds has to leave Bazel in a state that makes them fail.
- Hooks run without a terminal. A hook that has something to tell you should write it to a file
  of its own.
- To set an environment variable for a hook, run it through `/usr/bin/env`:
  `program = "/usr/bin/env"`, `arguments = ["NAME=value", "/path/to/script"]`.

Because the queue gives every worktree its own server lane, a hook is also the right place to
choose a worktree's Bazel output base; the queue accounts for each output base's volume when it
checks free disk space.

## Compatibility

| Area | Support |
|---|---|
| Distribution | macOS **Apple Silicon**, via Homebrew. |
| Managed resource policy and native recovery | Validated on **Bazel 8.4.2 and 9.2.0**. |
| Unsupported versions and complex overrides | Original arguments, same admission. |
| `bazel run --script_path` / `--norun` | Preserve native behavior. |
| Process scope | Calls through the activated PATH or explicit `exec`, for the same user. |

Absolute calls to unmanaged binaries and other users' processes bypass PATH
interception. The queue stores metadata, **not full argv, environment,
credentials or build output**. Existing project wrappers (`tools/bazel`) are preserved and do not make a call opaque: the preflight probe still has to confirm a supported server, otherwise its arguments are left unchanged. Managed
nested calls are rejected to avoid waiting behind their own parent.

## Tested against actual process failures

The current validation suite covers these contracts. Executed native results
and any limitations are recorded in the validation evidence below.

| Layer | Checks | Evidence covered |
|---|---:|---|
| Unit | 184 | Scheduling, sending a build back on lack of memory, injected recovery/liveness, resource samples, utilization and wait accounting, per-target memory estimates, framing, configuration and persistent drain state. |
| Process E2E | 70 | FIFO/rank, footprint of a server tree, per-job waits, action memory advice, priority overtaking, warning parallelism, pressure/swap recovery, a build sent back and run again, cancellation, restart, raw argument bytes, retained executables and failure diagnostics. |
| Installation | 17 | Interrupted setup, rollback, upgrades, original backups and shell activation. |
| Interactive PTY | 3 | Terminal input, Ctrl-C and Ctrl-Z/fg in a real shell. |
| Native Bazel | 15 per version | Parallel held actions under warning, paused guardians, interrupted retirement, orphan recovery, a test sent back and run again, and run handoff; matrix: 8.4.2 and 9.2.0. |

We deleted the original frontend executable during a live build and restarted
the coordinator; retained ownership and native run handoff still completed.
An unread stderr pipe also broke a recovery test. Its noisy-output ablation
reproduced the blocked client, and the consumed-output version passed.
[Read the validation evidence](docs/validation.md).

## Documentation

| Guide | Read it for |
|---|---|
| [Installation](docs/installation.md) | Migration, PATH integration and reversible setup. |
| [Architecture](docs/architecture.md) | Reservations, ownership, server lanes and recovery. |
| [Validation](docs/validation.md) | Fault tests and measured performance. |
| [Releases](docs/release.md) | Immutable artifacts, Homebrew and Actions credentials. |

<details>
<summary>Development commands</summary>

```sh
make all                    # Tests execute through Bazel
BAZELQUEUE_TEST_BAZEL=/absolute/path/to/bazel BAZELQUEUE_TEST_VERSION=8.4.2 make contract
make release
musts validate
```

Development requires Rust, Python and Bazel/Bazelisk (the controller is pinned
in `.bazelversion`). Cargo compiles test executables; local Bazel test targets
execute them and report their results. `make package-check ARCHIVE=... VERSION=...`
validates a production archive through Bazel.

Runtime code is Rust. Python is used for development PTY tests and opt-in
calibration. Tests isolate HOME, state and Bazel workspaces; ordinary suites
leave the user's live installation untouched.

</details>

Licensed under [MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE).
