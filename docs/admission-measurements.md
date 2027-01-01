# Admission research and measurements

## Sources and choices

[Bazel's resource flags](https://bazel.build/versions/9.2.0/reference/command-line-reference)
limit actions within a server. HOST_CPUS/HOST_RAM describe the host, not a share
coordinated between independent servers. Keep one global ledger and pass each
server numeric `--local_resources` shares. Keep `--jobs=64` separate so cache
checks do not wait behind local CPU limits. Experimental load-scheduling flags
are not a substitute for coordinating invocations.

[Ninja pools and GNU jobserver support](https://ninja-build.org/manual.html)
illustrate sharing finite tokens. Take that principle, without introducing
another build system or jobserver protocol.
[GNU Parallel](https://www.gnu.org/software/parallel/man.html) checks free memory
before starting work. Take the check, reject its suspension and kill/requeue
behavior: executing Bazel transactions retain reservations and foreground semantics.
[Buildkite queues](https://buildkite.com/docs/agent/queues) route work to agents;
its [capacity limits](https://buildkite.com/docs/platform/limits) sum machine CPU
shapes. Take summed reservations, not one fixed agent slot per local build.

Alondra #1330, commit `0fd2d0f1837cb940ced1e4561fe933f198e23a20`, uses native
memory percentage, swap-out deltas, anticipated memory growth and CPU overload.
Take those sensors and pending growth. Discard its 60-second memory window,
20%/30% free-memory floors and three-minute warning admission interval: those
protect agent sessions rather than maximizing build throughput. Like that
policy, bazelqueue now reacts to swap-out and swap growth; the
[November measurement](#disk-filled-with-swap-6-november-2026) explains why.
Swap occupancy that no longer grows and compressor size remain diagnostic.

## Disk filled with swap, 6 November 2026

Host: M3 Pro, 18 GiB RAM, v0.1.11. Swap filled the disk five times. `status`
showed warning pressure, 6819 MiB available, swap of 9-20 GB growing about
1 GB/min, three builds running and "full admission", while reservations summed
6 CPU / 8192 MiB. One job reserved 300 MiB while its server used more than 1 GB.

| Finding | Evidence |
|---|---|
| Swap counters never arrived | `swap_in_bytes`, `swap_out_bytes` and `compressor_mib` were null: the sampler required `HOST_VM_INFO64_COUNT` fields, and the kernel returned 62 of 104 with success |
| "Available" included memory in use | `kern.memorystatus_level` gave 6819 MiB; active + inactive + free + speculative was 6754 MiB; free + file-backed + purgeable was 2527 MiB |
| Swap growth was invisible to policy | Only simultaneous swap-in and swap-out above the threshold reduced admission |
| Reservations shrank to fit | Shares of what remained, with a 256 MiB minimum, regardless of the job's server |

Over 30 seconds of that load, swap counters moved 2053 swap-in pages (32 MiB at
16 KiB per page) while occupancy fell 40 MiB, with zero swap-out: the counters
are pages, and recovering pages is not a reason to hold. Available memory follows the
[XNU definition](https://cs.iossec.tech/xnu/latest/source/doc/vm/memorystatus_notify.md),
which counts active pages as available because they can be compressed.

The warning experiment below still stands: reduced admission costs speed. The
measured signals above replace warning as the protection against that swap growth.

## Queue stopped by CPU overload, 6 November 2026

Same host and day, v0.1.11, 11 logical CPUs, 6 CPU / 8192 MiB of capacity. From
`queue.sqlite3`, run summaries and the notices agents received:

| Finding | Evidence |
|---|---|
| Warning limited nothing in that version | `status` read "pressure warning" with "full admission"; one task saw the hold with normal pressure and 7557 MiB available |
| CPU overload held all new work | Above 4 per CPU (load 44) until below 3 (load 33): notices read "CPU overload", and builds started in bursts at 19:14, 20:03 and 21:57 |
| The queue sat empty with jobs waiting | No build ran from 20:25 to 21:34 with about 20 waiting; 10 jobs started between 19:12 and 21:34 |
| Waiting could not clear it | From 20:00 to 22:00 the queue reserved 13-17 % of its CPU and the host stayed at 99 % |
| The cost fell on short work | One job waited 91 minutes to run for 20 seconds, another 142 minutes |

What produced that load was not measured. A hold only helps against load the queue
causes, so CPU overload now halves new work instead of stopping it. Replaying those
23 jobs under that load, with the durations they really ran, the queue is never empty
while jobs wait and all 23 finish inside the 142 minutes in which 10 did.

Swap got the same treatment. Alondra logged 120 swap-out readings between 19:00 and
22:00, all above the 64 MiB/min threshold (lowest 72, hourly medians 238-308). It logs
them only while it holds nodes, so the sample is biased, but a full hold would have
stopped the queue at each of them. One reduced build with nothing else of ours running
keeps it moving; an almost full disk still stops it, because that one a build can make
worse ([7 November](#queue-stopped-by-low-disk-7-november-2026)).

## Queue stopped by low disk, 7 November 2026

Same host, v0.1.12, 10240 MiB of `disk_safety_mib`. Reported as a queue stuck under
warning pressure for hours. From the notices agents received, run summaries and
`queue.sqlite3`:

| Finding | Evidence |
|---|---|
| The hold was disk, not warning | Every notice in the two stopped windows (06:00-07:40, 08:30-10:30) read "low disk space"; `status` showed "pressure warning" because that field is macOS's level |
| Swap kept the disk under the margin | At 05:19: warning, swap 10210 MiB, 9060 MiB free; at 13:03: swap 7693 MiB, 10356 MiB free |
| Nothing started for two hours twice | No run started between 08:25 and 10:30; two jobs waited 1h56m and 2h18m, dozens ended waiting with 143 |

The queue did not fill that disk and waiting did not empty it. Low disk now admits one
reduced build with nothing else of ours running, as swapping does, which bounds what
the queue itself can write (2.2-4.2 GB per output base measured); below half the margin
it still holds. Replaying 23 jobs at 9060 MiB free, the queue is never empty while jobs
wait and every job finishes; before the change it held for the whole replay.

## Before-change ABBA measurement, 30 October 2026

Host: M3 Pro, 11 logical CPUs, 18 GiB RAM. Baseline v0.1.9, commit
`f7d3cf6b42a7a8113feb61297cb82027463133b9`, built with test-fixtures.
All runs used real Bazel 8.4.2 and the same sixteen Clang -O2 compilations of
1800 generated functions. HOME, queue state, sources and caches were isolated
under the task worktree. JVMs were warmed with `info`; action caches were empty,
remote cache reads disabled, jobs=64, one invocation per run.

The isolated pressure input selected full (1) or reduced (2) admission. Independent
kernel telemetry reported warning (2) in every physical sample, never critical.
No installed configuration was changed. VM counters were sampled each second
and at completion; every build succeeded and its final snapshot confirmed the budget.

| Order | CPU / MiB | Total seconds | Minimum free % | Mean host CPU % | Swap-in/out MiB | Compressor MiB before/after |
| --- | --- | --- | --- | --- | --- | --- |
| A1 | 8 / 9216 | 16.141 | 28 | 35.2 | 0.5 / 40.4 | 6624 / 6884 |
| B1 | 2 / 2304 | 25.315 | 29 | 30.9 | 2.2 / 0.0 | 6484 / 6360 |
| B2 | 2 / 2304 | 24.857 | 32 | 25.6 | 1.4 / 0.0 | 6300 / 6416 |
| A2 | 8 / 9216 | 16.447 | 27 | 36.5 | 0.5 / 430.4 | 6230 / 6574 |

Mean full time: 16.294 s; reduced: 25.086 s (**54% longer**). Host CPU is the
mean of Bazel profile system-CPU counters divided by eleven, including other
applications. Swap occupied 6902.94 MiB initially, 6943.31 MiB through the two
reduced runs, and 7373.75 MiB at the end. The last full run caused swap-out but
not corresponding swap-in; this does not establish bidirectional thrashing.

Reported queue wait was 0.0 s in all four runs. The guardian reported backend
run durations of 14.9 / 24.1 / 23.6 / 15.2 s; Bazel elapsed times were
14.828 / 24.081 / 23.524 / 15.152 s. Critical paths were 7.10 / 17.59 / 17.27 /
8.58 s. The total-time table also includes frontend, IPC and preparation overhead.

This small CPU workload supports removing the unconditional warning penalty.
It does not establish causal performance for arbitrary Swift/Rust builds,
prove that parallel invocations always improve makespan, or separate the CPU
effect from the smaller memory budget. Other applications were active.

Reproduce with the **baseline** feature binary, whose pressure input selects
both profiles:

```sh
cargo build --locked --features test-fixtures --bins
python3 tests/pressure_benchmark.py --binary target/debug/bazelqueue \
  --bazel /absolute/path/to/bazel-8.4.2 \
  --output-directory .scratch/pressure-experiment
```

Use a new output directory. It retains results.json with raw native samples,
profiles, logs and queue state. The benchmark shuts down only its own coordinator
and isolated Bazel server. A relative queue path avoids Unix socket path limits
inside long task worktree paths.

## Fast-lane measurement, 5 November 2026

Alondra at `origin/main`, the 22 patterns of its `musts run` (99 targets, 78
tests), Bazel 8.4.2 through bazelqueue, in a throwaway clone with its own output
base. RSS is the Bazel server's resident memory.

| Situation | Result | Wall time | Analysis | Peak RSS |
|---|---|---|---|---|
| Warm server, local action cache current | exit 0 | 3.5–4.8 s | 0.1–0.2 s | 0.70 GB |
| Cold server, local action cache current | exit 0 | 10.5–14.4 s | 4.7–7.4 s | 0.81 GB |
| Cold server, empty local action cache | exit 1 | 11.9 s | 4.7 s | 0.89 GB |
| New output base | exit 1 | 34 s | 19.8 s | — |
| One edited file, warm server | exit 1 | 3.3–3.8 s | 0.4 s | — |

The run that follows reuses the analysis (0.09–0.2 s). A different
`--invocation_policy` budget keeps the analysis cache and `--noblock_for_lock`
keeps the server, but a different worker count restarts the persistent worker
pool, so the check uses the run's worker count.

Only the local action cache counts. With a new output base and full BuildBuddy
and disk caches the check failed with 891 misses; the run right after had 923
remote and 767 disk cache hits. `--remote_cache=` and `bazel clean` give the same
failure. The check passes even when tests Bazel never caches exist; the run then
executes them (three in Alondra, 4 actions, about 5.7 s). Alternating `build` and
`test` in one output base changes the configuration and fails the check.

Exit 0 means up to date. Exit 1 (BUILD_FAILURE) means something would execute,
reported in the BEP as `failureDetail.execution.code = ACTION_NOT_UP_TO_DATE`, but
a real build error also exits 1. Exit 9 means the output base is locked by
another command. Only 0 admits.

bazelqueue's own records cannot replay this: 500 jobs (about 15 hours) and 200
summaries without arguments or executed actions. BuildBuddy received every
invocation: 4,648 completed builds and tests from 22 October to 5 November. An
invocation would have passed when its only local action cache misses were
unconditional test executions and nothing ran locally, remotely or from the disk
cache.

| Group | n | Would pass | Remote or disk cache only | Local work |
|---|---|---|---|---|
| `musts run` (almost all Alondra) | 1,084 | 13 % | 51 % | 36 % |
| All tests | 3,623 | 10 % | 41 % | 49 % |
| All builds | 1,025 | 16 % | 35 % | 49 % |

The first invocation in a workspace passed 0 of 42 `musts run` (6 of 407 overall),
hence the history requirement. After a successful invocation at most 120 s
earlier, 30 % passed; later, 13 %. Runs after a passing check took a median of
14 s (p75 79 s, p90 223 s) because of uncached tests. At the median queue wait of
863 s, the 139 passing `musts run` amount to about 33 hours of agent waiting in
two weeks; about 88 % of checks fail, each costing 3–14 s in its slot.

## Cheap runs behind the queue, 6 December 2026

Host: M3 Pro, 18 GiB RAM, v0.1.18, `max_builds = 2`, `fast_lane_slots = 2`. From the
run summaries and queue records of the last 24 hours: 1,704 `bazel test` runs, 1,541 of one
target, median run 1.5 s, median queue wait 20.9 s, p90 343 s, 54.6 hours waited against 15.9 hours
run. About 70 % were registered while another test of the same workspace was still pending.

Of the 330 runs that asked for the fast lane, by what the check decided:

| Outcome | Runs | Median wait | p90 | Total |
|---|---|---|---|---|
| Admitted (up to date) | 190 | 12 s | 123 s | 2.3 h |
| Declined (something would execute; median run 14 s) | ~104 | 64 s | 590 s | 5.8 h |
| Never checked | ~55 | 47-176 s | 409 s | 2.4 h |

| Finding | Evidence |
|---|---|
| The lane closed under CPU overload | `fast_lane` returned nothing unless pressure was normal, and overload (load per CPU above 4) halves only new builds; the live queue read "CPU overload" |
| Memory headroom decided most waits | Available memory 2,106 MiB less the 1,024 MiB safety left about 1,082 MiB; a check reserved 1,536 MiB even where the workspace's server was already resident. "Waiting for memory" was the last wait of about 90 % of these runs |
| Declined runs paid twice | A check of a few seconds, then the whole queue behind builds for a run of 14 s |

Merging queued `test` requests of one workspace was left out: flags must match and
each caller needs its own result, while admission alone moved the median far below
the target.

Replay, `cargo test --release --test replay -- --ignored --nocapture` with
`BAZELQUEUE_REPLAY_RUNS` pointing at a `runs` directory. It feeds every `build` and `test` of the
last day (1,706 tests when run), with its recorded registration time and run time, through the real
scheduler on virtual time (9 CPUs, 11,264 MiB, headroom 1,082 MiB, a 1.5 s check, 20 s as the
limit of a cheap run). Pressure was not recorded, so the share of each ten minutes spent overloaded is
the one fitted parameter. At 70 % the old rules give a median of 14.8 s, p90 385 s and 56.9 h of
waiting for all tests, against the measured 20.9 s, 343 s and 54.6 h.

| Overloaded share | Rules | Median wait, cheap runs | p90 | Total, all tests |
|---|---|---|---|---|
| 70 % | before | 11.0 s | 383 s | 56.9 h |
| 70 % | after | 0.0 s | 76 s | 21.8 h |
| 100 % | before | 246 s | 1,157 s | 217.8 h |
| 100 % | after | 0.0 s | 319 s | 55.4 h |

Cheap runs are those that ran 20 s or less. The replay leaves out hook and probe time, about 1 s of a
real fast-lane start, and models a workspace server as 1,200 MiB. Runs that really compile still
wait behind builds.

## Whole-machine job held the queue, 15 December 2026

`status` at 13:20: one test of 3 CPU / 6.4 GB had run for 29 minutes; the head of
the queue asked for 9 CPU, the whole capacity; five runs of 2 to 3 CPU that fit in
the 6 free CPU waited behind it. Memory and disk were normal ("full admission").
The head had used its four passes, and after them nothing could start ahead of
it, so the machine sat almost idle until the test ended.

Sources and choices:

- EASY backfilling (Lifka, IBM SP) reserves only for the head of the queue, at the
  time running work is expected to free enough for it, and lets later jobs start
  when they end before then or fit beside it. [Mu'alem and Feitelson, TPDS 2001](https://www.cse.huji.ac.il/~feit/papers/SP2backfil01TPDS.pdf)
  found it better than conservative backfilling, which reserves for every job, in
  most cases, and found user runtime estimates inaccurate. Take EASY.
- [Tsafrir, Etsion and Feitelson, TPDS 2007](https://www.cse.huji.ac.il/~feit/papers/Pred07TPDS.pdf)
  predict runtimes from the latest runs instead of asking users, and lengthen a
  prediction a job exceeds instead of killing it. Take both: there are no user
  estimates here, and a reservation never cancels running work.
- [Slurm](https://slurm.schedmd.com/sched_config.html) starts a lower-priority
  job only if it does not delay the expected start of higher ones, and a planning
  window shorter than the longest job can leave a large one pending for good
  ([slurm-users](https://groups.google.com/g/slurm-users/c/naw8bcqAsFo)). Take the
  rule; there is no window, the reservation covers the whole wait.
- Harchol-Balter and Downey, "Exploiting process lifetime distributions for
  dynamic load balancing" (SIGMETRICS 1996): a process that has run T seconds
  runs another T with probability about one half. Take it as the expected end of
  work already running when the reserved job arrived, which has no other bound.

Durations recorded on the host where this happened (one key per invocation):

| Measure | Value |
|---|---|
| Invocations with any wall time / with two or more | 182 / 73 of 512 |
| Next run within the longest of the earlier runs | 60 % |
| Next run within twice that longest run | 86 % |
| Ratio of next run to that longest: p50 / p90 / p95 | 0.88 / 2.65 / 4.18 |
| Wall time p50 / p90 / p95 / max | 20 s / 211 s / 341 s / 35 min |

Predictions therefore take twice the longest recent run and are allowed to be
wrong: a job that runs past its prediction delays the reserved job by the
overrun and is expected to end at once, so it opens no further gap; a job
without any recorded run keeps the old bound of four passes. The guarantee does
not rest on a prediction being right: only work running before the reserved job
arrived can push its shadow time back.

Scheduler tests on virtual time, without loading the machine:

| Test | Without the change | With it |
|---|---|---|
| The 15 December queue at minute 29 | Nothing starts ("6 free CPU stayed idle") | Runs of 2 and 3 CPU start; the 9 CPU job starts when the test ends |
| 60 runs of 2 CPU arriving every 3 minutes, each running twice its prediction | With every running job allowed to stretch the shadow time, the 9 CPU job starts at minute 198 | It starts by minute 43: the 30-minute blocker plus one run |


## `bazel mod` queries without a reservation, 26 December 2026

Seven days of run summaries: ten `bazel mod` calls waited 63 minutes in total to
run about five (worst: 1,302 s of queue for a 39 s run), while `query`, `cquery`
and `info` waited none. `mod` resolves external dependencies and can run module
extensions, so its memory was measured before admitting it without a
reservation.

Bazel 8.4.2 in `--batch` mode (client and server in one process tree) on an
11-CPU, 18 GiB Mac, three workspaces copied from `HEAD`, each call with an empty
output base, repository cache and HOME: the worst case, since every dependency is
fetched and every extension evaluated. Peak resident memory of the whole process
tree, sampled every 100 ms:

| Call | Workspace A (Rust) | Workspace B (Rust and Swift) | Workspace C (iOS app) |
|---|---|---|---|
| `query //...` (already unmetered) | 895 MiB | 435 MiB | 345 MiB |
| `mod graph` | 426 MiB | 487 MiB | 387 MiB |
| `mod graph --extension_info=all` | 321 MiB | 445 MiB | 363 MiB |
| `mod dump_repo_mapping` | 208 MiB | 268 MiB | 318 MiB |

The `mod` calls took 7 to 28 s and every one stayed below 500 MiB, under the
highest `query`, so the query types are admitted like `query`. The other query
types share the dependency resolution measured here and were not measured one by
one. `mod tidy` writes MODULE.bazel and was left as it was.

## Memory macOS can compress, 1 January 2027

Host: M3 Pro, 18 GiB RAM, v0.1.22, 9 CPU / 11264 MiB. Over 24 hours, runs queued for
77 hours, 51 % of them waiting for free memory. In the same hours the queue reserved
20 to 50 % of its memory and macOS reported normal pressure.

Free memory (free + file cache + purgeable) is exact for what costs nothing, and was
chosen in [November](#disk-filled-with-swap-6-november-2026) because counting every
active page filled the disk. It also gives no value to memory macOS frees by
compressing, which is how it runs all day. XNU says where that ends
([memorystatus_notify.md](https://github.com/apple-oss-distributions/xnu/blob/main/doc/vm/memorystatus_notify.md),
[vm_compressor_xnu.h](https://github.com/apple-oss-distributions/xnu/blob/main/osfmk/vm/vm_compressor_xnu.h)).
With N the uncompressed pages (active, inactive, free, speculative) and C the pages the
compressor occupies, on a Mac with more than 3 GB:

| macOS | Starts when | The compressor holds |
|---|---|---|
| Warning pressure | N < 0.50 (N + C) | more than 50 % |
| Writing to swap | N < 0.40 (N + C) | more than 60 % |
| Critical pressure | N < 0.34 (N + C) | more than 66 % |

N + C barely moves: it is the memory that is not wired. So the compressor can grow to
half of it before the warning. Each page it grows holds as many original pages as its
pages hold now (1.83 measured, never counted above 2), which frees the difference. Only
idle anonymous pages are compressed, so they bound it. Near the warning level the
figure reaches zero by itself.

736 readings in 25 minutes with builds running: pressure normal in 633, warning in 102 and
critical in one. Free memory is after the 1024 MiB margin and before the growth promised to
running builds:

| Figure | 5 % | 50 % | 95 % |
|---|---|---|---|
| Free memory | 1565 MiB | 2948 MiB | 4842 MiB |
| Added by compressing | 0 MiB | 1556 MiB | 2511 MiB |
| Share held by the compressor | 20 % | 36 % | 50 % |

| A build that needs | Fits free memory | Fits with compression |
|---|---|---|
| 2048 MiB | 83 % | 93 % |
| 3000 MiB | 48 % | 79 % |
| 4000 MiB | 16 % | 64 % |

macOS swapped for lack of memory once: 1596 MiB in 7 seconds, when the compressor went from 50
to 68 %, with critical pressure. The added figure was already zero before it, as XNU's
thresholds say.

These are replayed readings: they do not include the memory the extra builds would then
use. The swap, critical pressure and disk limits still apply after a start.

The other 38 % of the wait was reduced admission, held by "macOS is swapping" with normal
pressure and the compressor at 23 to 39 %, well below the level where macOS swaps. Each burst of
swap-out came with as much swap-in, while swap use fell from 4459 to 3348 MiB. macOS
was emptying swap files: to delete one it reads its pages and writes them to another
([vm_swap_reclaim](https://github.com/apple-oss-distributions/xnu/blob/main/osfmk/vm/vm_compressor_backing_store.c)),
and counts both.

| Counter, in pages | 19:45 | 19:54 | Change |
|---|---|---|---|
| Swapped out | 2,459,029 | 2,477,776 | 18,747 |
| Moved between swap files (`reclaim_swapins`) | 353,197 | 371,944 | 18,747 |

None of that swap-out came from a shortage, and it is no longer counted. The limit and its threshold
stay as they were.

Reservations were checked too. For 154 builds with two or more measured peaks, 1.25 times
the median of the earlier ones was 1.25 times the next peak at the median, and fell short
in about a quarter of them. Lowering it would trade waits for swap, so it stays.

## Memory slots, 1 January 2027

Same host, v0.1.23, an hour after the change above. Three test runs had waited up to 95
minutes asking for 5221, 10,218 and 11,264 MiB. The Mac never has that much free with other
builds and apps open, so they could only start with the queue empty, and after four passes
the rest waited for them too.

| Finding | Evidence |
|---|---|
| Most builds are small | 1399 kept peaks: median 1302 MiB, 75 % up to 2653, 90 % up to 5864, highest 10,275 |
| One large build made the next ones large | The 11,264 MiB came from the output base's last peak, 9026 MiB plus a quarter, not from the build that asked |
| Large builds already run below their peak | A whole test run worked with 1403 MiB reserved while its server alone had a footprint of 1888 MiB |

A reservation cannot stop a build from growing; it only decides when it starts. So a large
build now starts with a slot of a quarter of the capacity, 2816 MiB here, one at a time.
Three of them together could reach 27 GiB on this 18 GiB Mac, which is why the second waits.
