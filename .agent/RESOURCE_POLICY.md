# Resource Policy (global, applies to orchestrator + all subagents)

## Detected capacity

- 12 logical CPUs (Windows host).
- ~15.7 GB physical RAM.

## Budget

- Hard ceiling: 90% CPU (<= 10.8 cores busy) and 90% RAM (<= ~14.1 GB).
- Sustained target: 75-80% (<= 9 busy cores, <= ~12 GB).
- Reserve >= 10% for the OS and unrelated work.

## Enforcement in this environment

Windows Job Objects / cgroups are not available to the agent process, so the budget is
enforced by construction:

- `CARGO_BUILD_JOBS` is capped (default 6; lower when benchmarks run concurrently).
- No two heavy workloads (build, test, benchmark, fuzz, Lean) run at once unless their
  combined parallelism stays under the cap.
- Benchmark processes run alone (measurement contamination is also a statistical issue).
- Subagents are capped at 5 concurrent, and their commands inherit the same rules.
- The compiler's own worker pools must be clamped via `NUMLANG_MAX_THREADS`
  (see `src/resource.rs` once implemented) so `--threads 0` cannot spawn one thread per
  logical CPU unbounded.

## Memory

- Cargo builds are the largest consumer; cap their parallelism first.
- If free memory drops below ~4 GB, stop launching new heavy work and serialize.

## Measured state (2026-12-20)

- CPU load was at 100% during an unbounded full-suite run (4 test threads, each spawning
  compiler subprocesses). It was stopped and restarted at 2 test threads / 3 build jobs.
- Free physical memory was ~1.4 GB of 15.7 GB even with no NumLang processes running:
  the desktop environment (Defender ~2 GB, browser, IDE, several opencode instances)
  dominates. NumLang builds must therefore stay small (<= 3 codegen jobs) and must not
  run concurrently with the full test suite.
