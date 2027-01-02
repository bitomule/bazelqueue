# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.27](https://github.com/bitomule/bazelqueue/compare/v0.1.26...v0.1.27) - 2027-01-02

### Added

- start builds for as long as the Mac copes ([#86](https://github.com/bitomule/bazelqueue/pull/86))

### Changed

- builds start one after another for as long as the Mac copes: the next one waits while load or swap traffic is high, and for 30 seconds after the last one started
- a build starts with the CPUs the others leave idle, instead of `cpu_capacity` for every one

### Fixed

- a build that waits for another one in its own workspace says so from the start, not only once it is prepared

### Removed

- `memory_slot_mib`: a build needs only its Bazel server to start. A configuration that still has it loads, and the setting changes nothing

## [0.1.26](https://github.com/bitomule/bazelqueue/compare/v0.1.25...v0.1.26) - 2027-01-02

### Fixed

- send the newest build back when the Mac only moves memory in and out of swap ([#85](https://github.com/bitomule/bazelqueue/pull/85))
- replace a coordinator whose status names a limit this version lacks ([#83](https://github.com/bitomule/bazelqueue/pull/83))

## [0.1.25](https://github.com/bitomule/bazelqueue/compare/v0.1.24...v0.1.25) - 2027-01-02

### Added

- send the newest build back to the queue when memory runs out ([#82](https://github.com/bitomule/bazelqueue/pull/82))
- admit builds by the memory the Mac has now ([#81](https://github.com/bitomule/bazelqueue/pull/81))

### Fixed

- stop holding the queue for shells running the replaced shim ([#79](https://github.com/bitomule/bazelqueue/pull/79))

### Removed

- the search for shells running the script that bazelqueue replaced: such a shell, or a process list that could not be read, no longer holds the queue. The `legacy_draining` wait kind, the `legacy` field of `status --json` and the `track-legacy` request go with it
- the `legacy` and `pressure_recovery_samples` settings
- the one-large-build-at-a-time rule, the holds for CPU load and swap, and the reduced admission they used, with the `large_build`, `cpu_overload`, `reduced_admission` and `does_not_fit` wait kinds and the `constrained` field of `status --json`
- the `max_builds`, `swap_thrashing_mib_per_min` and `constrained_divisor` settings. A configuration with `max_builds = 1` no longer runs builds one at a time

### Changed

- a build starts when the Mac has free memory for it now: its usual peak, at most a memory slot. The rule is the same for every build, and any number run at once while there is room
- every build may use all the configured CPUs, shared by macOS, instead of a part fixed when it starts
- `memory_slot_mib = 0` means the default slot

### Fixed

- a build whose Bazel server was replaced while it waited is measured by its new server; its memory was counted as not used yet, which kept other builds waiting

- unknown settings in `config.toml` are ignored and named by `doctor`, `config show` and `setup` instead of stopping every command

## [0.1.24](https://github.com/bitomule/bazelqueue/compare/v0.1.23...v0.1.24) - 2027-01-01

### Added

- start large builds in a memory slot ([#77](https://github.com/bitomule/bazelqueue/pull/77))

## [0.1.23](https://github.com/bitomule/bazelqueue/compare/v0.1.22...v0.1.23) - 2027-01-01

### Fixed

- judge free memory and swap the way macOS does ([#75](https://github.com/bitomule/bazelqueue/pull/75))

## [0.1.22](https://github.com/bitomule/bazelqueue/compare/v0.1.21...v0.1.22) - 2026-12-30

### Fixed

- keep queued builds when macOS adjusts its clock ([#74](https://github.com/bitomule/bazelqueue/pull/74))
- end orphaned build actions even after their output base is deleted ([#73](https://github.com/bitomule/bazelqueue/pull/73))
- admit bazel mod queries at once ([#71](https://github.com/bitomule/bazelqueue/pull/71))

## [0.1.21](https://github.com/bitomule/bazelqueue/compare/v0.1.20...v0.1.21) - 2026-12-22

### Added

- stop admitting at a quarter of RAM compressed; setup --dry-run and undo ([#67](https://github.com/bitomule/bazelqueue/pull/67))

### Fixed

- let a second build start while macOS swaps if its memory is free ([#69](https://github.com/bitomule/bazelqueue/pull/69))
- end orphaned build processes; drop the compressed memory limit ([#68](https://github.com/bitomule/bazelqueue/pull/68))

### Internal

- run clippy and rustfmt in the Bazel build with a pinned Rust toolchain ([#65](https://github.com/bitomule/bazelqueue/pull/65))

## [0.1.20](https://github.com/bitomule/bazelqueue/compare/v0.1.19...v0.1.20) - 2026-12-14

### Fixed

- start jobs that fit around a whole-machine job and say why each one waits ([#63](https://github.com/bitomule/bazelqueue/pull/63))

## [0.1.19](https://github.com/bitomule/bazelqueue/compare/v0.1.18...v0.1.19) - 2026-12-11

### Added

- cheap runs use the fast lane under CPU overload and skip the check once predicted cheap ([#59](https://github.com/bitomule/bazelqueue/pull/59))

### Fixed

- reserve the memory builds really use and report queue waits by reason ([#62](https://github.com/bitomule/bazelqueue/pull/62))
- name the full disk in a failed build's summary and announce disk waits off a terminal ([#61](https://github.com/bitomule/bazelqueue/pull/61))

## [0.1.18](https://github.com/bitomule/bazelqueue/compare/v0.1.17...v0.1.18) - 2026-12-03

### Fixed

- a tools/bazel wrapper no longer forces exclusive 9-CPU admission ([#57](https://github.com/bitomule/bazelqueue/pull/57))

## [0.1.17](https://github.com/bitomule/bazelqueue/compare/v0.1.16...v0.1.17) - 2026-11-23

### Added

- run records keep targets, flags and cache hits, and a week of history ([#56](https://github.com/bitomule/bazelqueue/pull/56))

### Fixed

- bound bazelqueue state (leases, daemon.log, executables) and stop e2e tests littering /tmp ([#53](https://github.com/bitomule/bazelqueue/pull/53))

## [0.1.16](https://github.com/bitomule/bazelqueue/compare/v0.1.15...v0.1.16) - 2026-11-16

### Fixed

- a bazel run no longer holds a build slot while its program runs ([#51](https://github.com/bitomule/bazelqueue/pull/51))

## [0.1.15](https://github.com/bitomule/bazelqueue/compare/v0.1.14...v0.1.15) - 2026-11-13

### Fixed

- an unreadable shell during a fast-lane check no longer fails the build ([#48](https://github.com/bitomule/bazelqueue/pull/48))

### Internal

- run the validation suites and archive checks through Bazel

## [0.1.14](https://github.com/bitomule/bazelqueue/compare/v0.1.13...v0.1.14) - 2026-11-09

### Changed

- the queue no longer knows about output disks ([#45](https://github.com/bitomule/bazelqueue/pull/45))

### Fixed

- the resource estimate no longer inflates while the Mac swaps ([#46](https://github.com/bitomule/bazelqueue/pull/46))
- a slow external volume no longer sends builds to a nearly full internal disk ([#44](https://github.com/bitomule/bazelqueue/pull/44))
- keep worktree Bazel setup out of tracked files ([#42](https://github.com/bitomule/bazelqueue/pull/42))
- exclude worktree Bazel output from package discovery ([#41](https://github.com/bitomule/bazelqueue/pull/41))
- a shell that exits during legacy discovery no longer makes status and wait fail ([#39](https://github.com/bitomule/bazelqueue/pull/39))

### Internal

- explain jobs limits and queue reservations ([#43](https://github.com/bitomule/bazelqueue/pull/43))

## [0.1.13](https://github.com/bitomule/bazelqueue/compare/v0.1.12...v0.1.13) - 2026-11-07

### Added

- pick the output base disk before each build and judge free space where builds write ([#37](https://github.com/bitomule/bazelqueue/pull/37))
- show each queued job's position, reason and entry time in status --json ([#33](https://github.com/bitomule/bazelqueue/pull/33))
- point every worktree at the shared Bazel caches and cap the disk cache ([#35](https://github.com/bitomule/bazelqueue/pull/35))
- let a build carry a priority so urgent ones go first in the queue ([#32](https://github.com/bitomule/bazelqueue/pull/32))
- give each worktree its own Bazel output base ([#30](https://github.com/bitomule/bazelqueue/pull/30))

### Fixed

- keep the queue moving when swap holds the disk under the safety margin ([#38](https://github.com/bitomule/bazelqueue/pull/38))

### Internal

- document migrating existing checkouts and stopping the server before deleting a worktree ([#36](https://github.com/bitomule/bazelqueue/pull/36))
- pin per-worktree lanes and disk measurement, document the cost ([#34](https://github.com/bitomule/bazelqueue/pull/34))

## [0.1.12](https://github.com/bitomule/bazelqueue/compare/v0.1.11...v0.1.12) - 2026-11-07

### Added

- cut stalled Bazel jobs as a time failure and free their slot ([#27](https://github.com/bitomule/bazelqueue/pull/27))

### Fixed

- keep the queue moving under load and let small jobs pass ([#29](https://github.com/bitomule/bazelqueue/pull/29))
- admit builds on what the machine really has free ([#26](https://github.com/bitomule/bazelqueue/pull/26))

## [0.1.11](https://github.com/bitomule/bazelqueue/compare/v0.1.10...v0.1.11) - 2026-11-05

### Added

- start up-to-date builds and tests at once through a fast lane ([#23](https://github.com/bitomule/bazelqueue/pull/23))

### Internal

- run the native Bazel contract without GitHub or the registry ([#25](https://github.com/bitomule/bazelqueue/pull/25))

## [0.1.10](https://github.com/bitomule/bazelqueue/compare/v0.1.9...v0.1.10) - 2026-10-30

### Changed

- share local build capacity without a warning pressure penalty ([#20](https://github.com/bitomule/bazelqueue/pull/20))

### Fixed

- recover orphaned quarantine reservations without stalling the queue ([#22](https://github.com/bitomule/bazelqueue/pull/22))

## [0.1.9](https://github.com/bitomule/bazelqueue/compare/v0.1.8...v0.1.9) - 2026-10-27

### Fixed

- let Bazel check the cache beyond the reserved CPUs and size local tests by their reservation ([#19](https://github.com/bitomule/bazelqueue/pull/19))
- remove job receipts once the coordinator has recorded them, and prune receipts of forgotten jobs ([#17](https://github.com/bitomule/bazelqueue/pull/17))

## [0.1.8](https://github.com/bitomule/bazelqueue/compare/v0.1.7...v0.1.8) - 2026-10-23

### Fixed

- share estimates across runs that only change test filters, and size new runs from their repository ([#15](https://github.com/bitomule/bazelqueue/pull/15))

## [0.1.7](https://github.com/bitomule/bazelqueue/compare/v0.1.6...v0.1.7) - 2026-10-23

### Fixed

- size repeated builds and tests from their last runs so small ones share the machine ([#13](https://github.com/bitomule/bazelqueue/pull/13))

## [0.1.6](https://github.com/bitomule/bazelqueue/compare/v0.1.5...v0.1.6) - 2026-10-22

### Added

- tell agents how a queued build ended in one call ([#12](https://github.com/bitomule/bazelqueue/pull/12))

### Fixed

- let setup upgrade the coordinator while jobs are queued or running ([#9](https://github.com/bitomule/bazelqueue/pull/9))

### Internal

- el Harness de e2e espera a guardianes y coordinadores antes de borrar su carpeta ([#11](https://github.com/bitomule/bazelqueue/pull/11))

## [0.1.5](https://github.com/bitomule/bazelqueue/compare/v0.1.4...v0.1.5) - 2026-10-20

### Fixed

- stop hooks, read-only commands and clean from reserving the whole machine ([#7](https://github.com/bitomule/bazelqueue/pull/7))

## [0.1.4](https://github.com/bitomule/bazelqueue/compare/v0.1.3...v0.1.4) - 2026-10-13

### Fixed

- hand the coordinator over to the installed release during setup ([#5](https://github.com/bitomule/bazelqueue/pull/5))

## [0.1.3](https://github.com/bitomule/bazelqueue/compare/v0.1.2...v0.1.3) - 2026-10-13

### Fixed

- *(packaging)* expect CHANGELOG.md in the release archive ([#3](https://github.com/bitomule/bazelqueue/pull/3))

## [0.1.2](https://github.com/bitomule/bazelqueue/compare/v0.1.1...v0.1.2) - 2026-10-13

### Added

- keep building with a reduced budget under memory-pressure warning ([#2](https://github.com/bitomule/bazelqueue/pull/2))

### Internal

- replace broken Mermaid rendering with static queue diagram
- remove personal queue migration from README
- remove Makefile-specific README framing
- redesign README with visual queue guide
- record verified Homebrew publication and live activation
