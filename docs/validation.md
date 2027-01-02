# Validation evidence

The implementation has deterministic scheduler/framing tests, foreground process
E2E tests, installation interruption E2E tests, native Bazel contract tests, and
interactive-shell PTY tests. CI executes the ordinary suite and a separate real
Bazel 8.4.2/9.2.0 matrix.

A passing compile alone is insufficient. The required scenarios include queued
FIFO/rank, resource sums, pressure/recovery, frontend SIGKILL, coordinator restart,
guardian loss with a live child, native server idleness, exact argv/stdin/stdout,
target exit 9, reversible installation, upgrade rollback, interruption replay,
backup tampering, PATH activation, and Ctrl-C/Ctrl-Z/fg.

The native guardian-loss test holds a real Bazel action through a socket barrier,
verifies that the server rejects an idle probe while busy, kills the guardian,
observes quarantine and a waiting successor, then releases the action and checks
that only completed native work permits the successor. Test output and musts
ledger evidence distinguish native validation from fixture-only checks.

Installation tests inject controlled cutpoints before and after journal/image
application, during rollback and after commit. Re-entering the installer must
restore or finalize the correct state; upgrade failure must retain the prior
managed installation and original uninstall backups.

All fixtures use temporary HOME/state/workspaces. Real Bazel caches stay outside
the test workspace, including the repository-contents cache requirement in 9.2.
No ordinary test touches the live ~/.alondra, Keychain, launchd, Pi or user shims.

Performance measurements must separate queue/IPC overhead, warm/cold builds,
per-call latency, total makespan, memory pressure and swap activity. CPU-only
utilization and a cached no-op build do not prove maximum compile throughput.
Raw machine-specific calibration is stored locally; published comparisons state
their machine, workload and limitations.

An opt-in compiler experiment is available in `tests/calibrate.py`. It compares
one and two admitted builds across two isolated workspaces, using sixteen fresh
Clang `-O2` compilations per profile with warm JVMs and native pressure telemetry.
Pass `--binary`, `--bazel`, and an external `--output` JSON path. It does not
modify the installed configuration. Treat its result as evidence for this CPU
workload; Swift/Rust compilers and worker-heavy builds need their own measurements.

Local verification on an M3 Pro with 11 logical cores and 18 GiB RAM used
14 unit tests, 17 process E2E tests, 17 installation tests, 3 interactive PTY
tests, and 7 real Bazel contracts on each of 8.4.2 and 9.2.0. The native
contracts include simultaneous held actions in distinct workspaces and two
queued builds completing while a run target remains alive.

The original compiler calibration performed one sample per profile (historical
evidence for the original default, superseded by the new admission policy):

| CPU tokens | Concurrent builds | Total time | Native pressure before / after |
| --- | --- | --- | --- |
| 8 | 1 | 22.179 s | normal / normal |
| 8 | 2 | 22.105 s | normal / warning |
| 10 | 2 | 93.200 s | warning / normal |

These are total command times, including queue admission. The third sample
started under memory pressure and waited for admission; it does not establish
compiler speed. The first two samples do not demonstrate a meaningful throughput
gain from simultaneous invocations. The original local selection was 8 CPU tokens,
9 GiB reserved memory and one build, with parallel actions inside that build.
Other workloads should be calibrated before increasing invocation concurrency.

The warning/full versus reduced ABBA experiment, research and limitations are in
[Admission research and measurements](admission-measurements.md). New pure tests
cover injected pressure, swap-out and swap growth, low disk, missing sensors, counter
resets, pending memory growth, fair resource sharing and hourly utilization.
Process E2E covers half-size admission under CPU overload, parallel builds under
warning, one reduced build under swap growth and critical pressure, the hold for low
disk, and recovery while grants remain fixed. The native parallel-action
contract uses all seven configured CPU tokens, including the uneven remainder.

The admission change was validated with 67 unit tests, 29 process E2E tests,
17 installation transaction tests and 3 PTY tests, plus nine native contracts
per Bazel version. Seven review counterexamples failed before their fixes
(four initial failures, one stale-memory failure and two follow-up failures),
then passed. Separate ablations restoring the warning penalty and disabling
resource sharing each failed the corresponding regression test. Two independent
reviewers and a separate verifier completed three rounds with no findings left.

A noisy native recovery contract emits 128 KiB of stderr. Its test consumer
uses a file sink: an unread pipe can block the native client even after the
server finishes, and the queue correctly continues accounting for that client.
The negative ablation with an unread pipe must fail successor admission; the
consumed-output version must pass all busy/quarantine/idleness checks.

Formatting and Clippy run inside the Bazel build, not through the Cargo on the
machine. `MODULE.bazel` pins Rust 1.96.0 (the `rust-version` and the toolchain CI
used to install), and `lint.bazelrc`, which `.bazelrc` imports with `try-import`, attaches
rules_rust's `rust_clippy_aspect` (`-D warnings`) and `rustfmt_aspect` to every
build of this workspace. The isolated workspaces the contract tests create load
`.bazelrc` without that file, so they never need rules_rust. `bazel build //...` (`make lint`)
therefore fails locally on the lints and formatting the CI sees, whatever Rust the
machine has. The `rust_*` targets in `BUILD.bazel` exist for these checks; the
test executables still come from Cargo as described below. `make fmt` rewrites the
formatting with Cargo's rustfmt.

The current `make unit`, `make e2e`, `make contract` and `make terminal` entry
points execute Bazel test targets. Their development-only Rust adapter compiles
Cargo test executables and runs them directly; it never invokes `cargo test`.
Unit, feature-enabled E2E and adapter compilations use separate Cargo target
directories. Bazel declares the source inputs and serializes these local tests;
results are not cached, while Cargo compilation remains incremental. This is a
local bridge, not a remote/hermetic Rust toolchain. Native tests need an explicit
`BAZELQUEUE_TEST_BAZEL` and `BAZELQUEUE_TEST_VERSION`. `//:regression` runs the
older-version state regressions, including a check against accidentally empty test
filters. Package checks also run through Bazel with an explicit archive/version.
The pinned controller runs the native matrix on both backend versions.
`//:controller` also analyzes an isolated workspace with the tested Bazel 9 and a
workspace-local output root. Disabling the repo contents cache in this repo's
Bazel configuration prevents Bazel 9's cache-location guard from aborting it.

Earlier validation entries below describe the commands used at that time. They
are historical evidence, not claims that those commands were rerun for a release.

`make contract` needs the network only once per Bazel version. The native
workspaces turn off rule autoloading, which would otherwise download
rules_java, rules_shell, rules_python and rules_cc from GitHub into every
fresh output base. The first native test seeds a module lockfile and a shared
repository cache under `target/bazel-e2e/tmp` by building and testing once. Every
later workspace reuses them and neither the registry nor GitHub is contacted.
CI caches both directories. On 5 November 2026, with every download refused
through a dead proxy, the 13 native tests passed against Bazel 8.4.2 and
9.2.0. With the previous helpers they failed at registry resolution.

Retained-image tests delete the original frontend executable after admission,
restart the coordinator, and require unchanged ownership and successful native
run handoff. A targeted SIGINT test addresses the frontend PID directly and
requires the owned backend and caller to terminate with the same signal.

The published v0.1.1 archive and SHA256 were downloaded back from GitHub and
verified before Homebrew installation. `brew test bitomule/tap/bazelqueue` passed.
Live user activation preserved the original shim bytes/symlink and main bazelrc
fingerprint. A fresh login shell in a temporary workspace resolved both names
to the native shims. Two real calls reported queue positions 1 and 2, waited
behind drain, and completed successfully after resume. Another agent's queued
clean command also completed through the installed queue. The queue was left
resumed; no running user build was terminated.

## Cache checks beyond the reserved CPUs

`--jobs` used to equal the reserved CPUs and `--local_test_jobs` was 2. Under
memory pressure the queue reserves 2 CPUs, so a cold build checked and fetched
its cache hits two at a time. Measured on Alondra at 195f391, the 63 `bazel
test` targets of its `MUSTS.yml` in one command, each run in a fresh worktree
with its own output base and `--repo_contents_cache=` (the shared repository
cache had a broken entry that day). Every run below was admitted with 2 CPU /
2304 MiB; v0.1.8 therefore passed `--jobs=2`, this change `--jobs=64` with
`--local_resources=cpu=2`.

| Cached test results, same disk and remote cache | v0.1.8 | `--jobs=64` |
| --- | --- | --- |
| Cold command | 233 s | 78 s |
| Cold remote cache checks (wall / summed) | 73.4 s / 107.8 s | 19.9 s / 7.7 min |
| Cold critical path | 11.8 s | 18.0 s |
| Warm command, after the server exited | 40 s | 51 s |

With `//crates/alondrad:alondrad_test` executed locally (about 5 minutes on
the critical path) the cold command took 8.4 min before and 7.1 min after, and
remote cache checks 102.7 s and 28.8 s of wall time. That test timed out at
300 s in three of four local runs, before and after; with 2 reserved CPUs both
versions run at most two tests at once.

Memory was sampled every 2 s while each command ran. Other builds kept the Mac
at the warning level throughout (87–100 % of samples, in both versions). The
`--jobs=64` runs never reached critical and kept at least 21 % free; the
v0.1.8 runs reached critical in 35 % of one warm run's samples and 18 % free.
Swap grew 0.4–2.1 GiB per run in both.

## Orphan quarantine and disk-full completion (30 October 2026)

The live 0.1.8 coordinator (84301) held request
`96533-1793367982921034000` in quarantine with 2 CPU / 2304 MiB. That consumed
the entire warning budget, with requests queued and no managed build running.
Its guardian 96533 and client 78122 were gone; server 78014 remained. Its output
base's command log explicitly reported `No space left on device` during
dependency extraction. Neither a completion receipt nor a saved summary existed.
This does not establish why the guardian died.

The same recovery path remained on freshly fetched main at f7d3cf6. A direct
nonblocking `info server_pid release` query on the affected output base reported
`Killed non-responsive server process (pid=78014)`. Bazel replaced that server;
the coordinator then released the quarantine and status showed request
`42696-1793368547389235000` running. No queue cancellation was sent. The cache
volume had 10 GiB available at inspection time.

The regression suite injects native liveness outcomes, guardian/client state,
elapsed recovery time and ENOSPC without filling any real volume. It checks
successor admission after recovery, preservation of real execution reservations,
late results and reconnects, PID/birth mismatches, authenticated busy versus hung
RPCs, and completion delivery when receipt storage fails. Native contracts use
held actions and isolated HOME/state/output bases; they retain capacity for a
busy client, admit a successor after verified idleness even with a paused
guardian, and verify a stopped leaf server's exit before admitting its successor.
A child-process barrier checks that leaf verification refuses a nonleaf without
signalling its child. Execution and ablation results are recorded with
the PR and the committed validation ledger.

Stalled jobs are tested without waiting: readings carry virtual time, so a job
crosses its window in two reads. E2E tests cover a running job that exits 124 with
its server killed before the successor starts, a quarantined server with no output
base, a tree with a live child, a client that lost its guardian, and a slow job
that is never cut. Real sockets and a real process tree prove the client count and
the tree kill. A native contract stops a real server, deletes its metadata and
waits out a real one-minute window on Bazel 8.4.2 and 9.2.0. Measuring also found
that Bazel 9.2.0 writes no `command.log`, which narrowed the rule for jobs with
children.

The native contracts first failed under load on both versions. Timing every preflight
showed why: a cold `bazel info` took 5 to 14 seconds at load 15 to 30, and 20 at load
50. Each of the two failures in a per-test run had a preflight cut at the 15-second
limit, which leaves the job unmanaged and without a recorded server. One passing test
also had a cut preflight, because it does not depend on the first job being managed.
The limit is now 120 seconds, and the test deadlines that wait for a real server
outlast it. With those limits committed, all 14 contracts passed on 8.4.2 and on 9.2.0
at load 8 to 33. Thirteen hand ablations, including the limit itself, each failed
their test and passed once restored.

The final ordinary `make all` run passed 160 unit tests, 44 process E2E tests,
17 installation transaction tests and 3 PTY tests. The locked production release
build and `musts validate` also passed. Two isolated ablations removed orphan
retirement and restored receipt-before-message short-circuiting, respectively:
both regressions passed before removal, failed without the fix, and passed after
restoration. Three review rounds fixed seven findings; a separate directed
verifier found none remaining. A further deterministic receipt interleaving
failed with a pending recovery reason masking the saved disk-full diagnosis;
preferring the completion summary and removing provisional waiting text fixed
it. The review was orchestrated manually because this session had no workflow
tool.

All three new native contracts passed on both Bazel 8.4.2 and 9.2.0: recovery with
a paused living guardian, fresh liveness checks after interrupted retirement,
and termination/exit verification of an unresponsive orphan before successor
admission. The complete local native runs were **11/12 on 8.4.2** and **10/12 on
9.2.0**, so they are not represented as clean matrix runs. On 8.4.2, the existing
parallel-action contract hit its 30-second action-start watchdog; an unchanged
diagnostic copy subsequently passed (33.06 seconds total), as did a copy of main
9f2bf16 (20.39 seconds total). On 9.2.0, the existing idle-probe contract found no
recorded server after a successful build, and the hooks/parallel contract hit the
action-start watchdog. The isolated idle-probe diagnostic then passed (21.97
seconds). Neither deadlines nor assertions were relaxed. Native preparation's
15-second probe and exclusive fallback are unchanged from main; these observations
do not by themselves establish the cause of the intermittent failures. CI's
complete native matrix remains a separate release gate.

The ordinary suite also exposed an intermittent failure in the existing hot
migration/restart contract: one run timed out with no coordinator snapshot
(30/31 process E2E passed). Its diagnostic run passed unchanged in 1.46 seconds;
the corresponding main contract passed in 1.60 seconds. Two earlier complete
ordinary runs passed 31/31. The failed run is retained rather than counted as a
clean pass, and no timeout or assertion was weakened.
