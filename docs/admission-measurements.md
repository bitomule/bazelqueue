# Admission research and measurements

## Sources and choices

[Bazel's resource flags](https://bazel.build/versions/9.2.0/reference/command-line-reference)
limit actions within a server. HOST_CPUS/HOST_RAM describe the host, not a share
coordinated between independent servers. Each server gets the CPUs the others leave idle
when it starts ([why](#admission-by-how-the-mac-copes-2-january-2027)). Keep `--jobs=64` separate so cache
checks do not wait behind local CPU limits.

[Ninja pools and GNU jobserver support](https://ninja-build.org/manual.html)
illustrate sharing finite tokens. Take that principle, without introducing
another build system or jobserver protocol.
[GNU Parallel](https://www.gnu.org/software/parallel/man.html) checks free memory
before starting work. Take the check and reject its suspension. Its kill and requeue is used
only as an [emergency brake](#sending-a-build-back-2-january-2027), with the foreground call kept.
[Buildkite queues](https://buildkite.com/docs/agent/queues) route work to agents;
its [capacity limits](https://buildkite.com/docs/platform/limits) sum machine CPU
shapes. Take measured memory, not one fixed agent slot per local build.

Alondra #1330, commit `0fd2d0f1837cb940ced1e4561fe933f198e23a20`, uses native
memory percentage, swap-out deltas, anticipated memory growth and CPU overload.
Take the sensors and pending growth. Discard its 60-second memory window,
20%/30% free-memory floors and three-minute warning admission interval: those
protect agent sessions rather than maximizing build throughput. Compressor size is
diagnostic.

The dated sections below record what was measured and decided that day. `max_builds`, one
large build at a time and the memory slot, which some of them introduce, are gone.
[The last section](#admission-by-how-the-mac-copes-2-january-2027) is the rule in use.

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

The script and the reduced profile it compared went with that profile.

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

## Admission by the memory the Mac has now, 2 January 2027

Host: M3 Pro, 11 CPUs, 18 GiB RAM, v0.1.24, 9 CPU / 11264 MiB. In 86 hours of accumulated
waiting, 37 % was "macOS is swapping" or reduced admission, while the Mac stayed usable.
One question replaces the one-large-build rule, the CPU load and swap limits, and the sum
against a configured total: does the Mac have room now for what this build needs to start?

**CPU load does not say whether the Mac is usable.** 142 readings of how late a
sleep woke and how long starting a process took, with builds running:

| Load average | Late wake-up, median / worst | Process start, median / worst |
|---|---|---|
| 0–22 | 2.6 / 5.1 ms | 4.4 / 18.7 ms |
| 22–44 | 3.3 / 5.6 ms | 5.7 / 57 ms |
| 44–66 (the old limit started at 44) | 2.5 / 5.4 ms | 5.4 / 23.6 ms |
| above 66 | 3.0 / 5.1 ms | 6.8 / 60.2 ms |

**Swap is late news.** An hour of readings every 10 seconds (347) had three real bursts of
swap-out, without the pages macOS moves between its files. Before each of them the room
left after the margin was 1340, 2331 and 1346 MiB: below a 2816 MiB slot, so memory alone
already stopped the next slot. After them it was 5200 to 6100 MiB, and that is when the old limit held
the queue: its 18 readings had 5881 MiB of room at the median.

**A build whose server Bazel replaced was measured as empty.** A queued build is prepared
against one Bazel server. That server can leave while the build waits, and Bazel starts
another that the queue did not know. One such build was measured at 4 MiB for its whole run while its
server held up to 9010 MiB, so its 2816 MiB stayed promised on top of what was already out
of free memory. The queue now follows `server/server.pid.txt` of the output base, after
checking the process's arguments.

**What would have started.** 145 readings of the live queue in 25 minutes, every one with builds
waiting, given to this scheduler. Each reading stands alone: it does not include the memory
the extra build would use, nor what happens next.

| | Readings where another build starts | Builds running, mean |
|---|---|---|
| v0.1.24 | | 2.90 |
| New rule, replaced server not followed | 3 of 145 | 2.92 |
| New rule | 136 of 145 | 3.86 |

Two builds account for the replaced servers, so that share will differ on other days.

**Bazel's own load scheduling does not work on macOS.** `--experimental_cpu_load_scheduling`
starts an action when the measured CPU has room. macOS repeats its CPU counters when they are read more often
than about once a second, and Bazel reads them for every action. Forty-four sleeping
actions, `--jobs=64`, isolated workspace:

| Bazel | Flags | Result |
|---|---|---|
| 8.4.2 | `cpu=1000` | 44 at once, 20.8 s |
| 8.4.2 | `cpu=1000` and the flag | 1 to 3 at once; 5 of 44 done in 60 s, with CPU to spare |
| 8.4.2 | `cpu=11` and the flag, Mac at 100 % CPU | One at a time |
| 9.2.0 | `cpu=1000`, with and without the flag | 44 at once, 20.6 and 20.5 s |
| 9.2.0 | `cpu=11` and the flag, Mac at 100 % CPU | 11, then 22, then 33 at once: the load is ignored |

The Java runtime in 8.4.2 turns the repeated counters into no reading, and that refuses
every action but the first; the one in 9.2.0 turns them into an idle CPU. So every build gets all
the configured CPUs and macOS divides the time, which also gives a build the whole
machine when the others end.

**The estimate of what compressing frees stays.** `vm_stat` suggested 3.3 pages stored per
page occupied, but it counts pages already written to swap. In memory the ratio was 1.83 at
the median (1.65 to 2.03 from 5 to 95 %), which the limit of 2 fits.

Not proven yet: how memory behaves when several builds each run a full machine of actions.
A build may plan `action_memory_mib` of actions whatever it needed to start, and it can
grow after the others were admitted. Admission then stops, and if the Mac still
runs out, the [newest build goes back to the queue](#sending-a-build-back-2-january-2027).

## Sending a build back, 2 January 2027

Same host. Admission cannot stop a build from growing after it starts, so the Mac can still
run out of memory. What XNU does then, with N and C as
[above](#memory-macos-can-compress-1-january-2027)
([vm_compressor.c](https://github.com/apple-oss-distributions/xnu/blob/main/osfmk/vm/vm_compressor.c),
[kern_memorystatus.c](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/kern/kern_memorystatus.c),
[kern_proc.c](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/kern/kern_proc.c)):

| macOS | When |
|---|---|
| Enters critical pressure | N < 0.34 (N + C) |
| Leaves critical pressure, and stops writing to swap | N > 0.40 (N + C) |
| Gives swap writes full disk priority | N < 0.29 (N + C) |
| Slows down a process that holds over a quarter of the compressed pages | N < 0.18 (N + C) |
| Kills the process that holds over half of the compressed pages, or shows "Your system has run out of application memory" | Swap files are almost full and the next one cannot be created, or the compressor has no room |

The second row is the signal. At critical pressure macOS is always writing to swap, and it
stops both at the same level. So the time spent there is the time during which swapping has
not kept up, whatever the disk speed.

It is not enough by itself. On 2 January, with version 0.1.25, the Mac never reached critical
pressure and still spent 12 minutes at load 320 to 880 with 13 GB of swap, moving the same
memory in and out while tests ran into their time limits. What those minutes have that no
other has is the swap traffic in both directions. Readings every 10 s from 01:00 to 08:20,
by the lower of the two rates over each minute:

| Both directions over, for a minute | When |
|---|---|
| 10 MiB/s | 22 episodes, most of them with the Mac usable |
| 20 MiB/s | 16 episodes |
| 40 MiB/s | 04:12 to 04:17, four moments of a minute or two until 05:46, and 08:09 to 08:20: 4 builds or more each time, with tests cut by their time limit |

Writing alone is what macOS does to make room, and says nothing. So the second signal is 40
MiB/s in both directions over a whole minute and over its last ten seconds.

| Candidate | On the recorded readings |
|---|---|
| One critical reading, or a burst of swap-out | Would have stopped a build in the one event measured, 1596 MiB in 7 seconds, which passed by itself |
| Warning pressure | 102 of 736 readings, up to 86 seconds in a row, with builds ending normally |
| Ten critical seconds of the last fifteen | Nothing in either recording |

In that event one reading was critical and its neighbours, two seconds away on each side, were
not: less than 4.2 seconds. Ten seconds is over twice that. At the highest rate measured there,
1075 MiB in 2 seconds, ten seconds write about 5 GiB of swap, which fits in the free disk
that admission asks for. The window of fifteen seconds keeps a moment under the level from
hiding a shortage. Two swap files of 1 GiB is the floor for the swap volume.

The two recordings, through the real rule with each reading held until the next one
(`cargo test --test replay replay_memory -- --ignored --nocapture`, with
`BAZELQUEUE_REPLAY_MEMORY` naming a file of readings):

| Recording | Readings | Critical | Builds stopped |
|---|---|---|---|
| 1 January, every 2 s, 25 minutes | 736 | 1 | 0 |
| 2 January, every 10 s, 81 minutes, load up to 108 | 473 | 0 | 0 |

In the second one a new process started in 118 ms at worst and a sleep ended at most 23 ms
late, so the Mac responded well throughout.

Neither recording contains a collapse. That ten seconds come early enough is a conclusion from
XNU's order of events and the measured swap rate, not something observed.

The memory the stopped build frees would be enough for the slot any build starts with, so it
would begin again at once and push out the older one. That is why it waits for all it had.

Pausing the build (`SIGSTOP`) instead of stopping it was rejected. A paused process keeps
its memory: macOS can only compress it or write it to swap, which is what it is already failing
to do. And test timeouts count wall time. On Bazel 8.4.2 a test that sleeps 4 seconds passes with
`--test_timeout=6`; with its Bazel server and everything below it paused for 8 seconds, it ends in
`TIMEOUT` as soon as it resumes, and the build fails with exit code 3.

## Admission by how the Mac copes, 2 January 2027

Same host, versions 0.1.25 and 0.1.26, readings every 10 seconds from 00:56 to 10:57. The
rule in use started a build when a slot of memory was free, and the size of that slot had to be
changed by hand all night. No value was right for long:

| `memory_slot_mib`, CPUs per build | What happened |
|---|---|
| 2816, 9 | Load 190; 30 tests cut by their time limit |
| 5120, 3 | Load 30 with builds waiting |
| 2048 to 2560, 3 | 6 or 7 builds at once. Load 63, then over 200, and once 880 with 15 GB of swap |
| 4096, 3 | 2 or 3 builds at once; in over a third of the readings with builds waiting, load was under 40 |

A build that finds everything in the cache takes almost nothing, and one that compiles
takes gigabytes, minutes after it started. The same slot is too much for one and too little for
the other.

The readings before each start tell more. 107 builds of a minute or more started beside another
one. A start was bad when load went over 150 in the ten minutes after it (34), and good when it stayed
at 110 or under (64). By the minute before the start:

| Next build waits at | Bad starts let through | Good starts let through | Readings with room, of those with builds waiting |
|---|---|---|---|
| Load 4 per CPU, 10 MiB/s read, 20 MiB/s written | 6 of 34 | 47 of 64 | 37 % |
| **Load 6, 10 MiB/s, 20 MiB/s** | **8 of 34** | **51 of 64** | **51 %** |
| Load 8, 10 MiB/s, 20 MiB/s | 9 of 34 | 55 of 64 | 57 % |
| Load 6, 20 MiB/s, any write | 10 of 34 | 57 of 64 | 55 % |

These are the readings of a queue that followed another rule: with fewer bad starts, more of
the night would have had room. An earlier section found that the Mac stays usable at high load. That
still holds, and it is not what load is for here. Tests have time limits, and with 4 builds
load was 118 at the median and tests were cut.

Load is an average over a minute, and a Bazel server takes seconds to grow, so builds that start
together are judged by the same readings. The 30 seconds between starts are for that. A build
that ends sooner leaves its turn at once, and most runs last a second or two.

**CPUs.** With three CPUs for every build, one alone leaves the Mac idle; with nine, each of
several builds runs nine actions at once. So a build starts with what is idle then.

**First run with it.** 25 minutes of ordinary work on the same host, against the 40 before with
`memory_slot_mib = 3072` and 3 CPUs per build. Before, builds waited for free memory in 50 of 179
readings, 46 of them with load under 66. With the rule, only swap traffic held a build, in 6 of 145
readings: one minute. Load was 36 on average and 81 at most, against 35 and 96. Few builds
were asked for, never more than three at once, so this says nothing yet about a full queue.

**Bazel's load scheduling still ignores macOS's load.** Forty actions that sleep 4 seconds,
`--jobs=64`, `cpu=11`, Bazel 10.0.0rc5, with the Mac's CPU at 87 to 97 %: 11 at once without
`--experimental_cpu_load_scheduling` and 22 with it, where a working one would start fewer. That version fixes deadlocks of
the flag ([#28713](https://github.com/bazelbuild/bazel/issues/28713)) and reads the load from the
same counters as 9.2.0.
