---
name: performance-profiling
description: Measure, profile and prove performance changes instead of guessing
version: 1.0.0
metadata:
  d-agent:
    category: engineering
    tags: [performance, profiling, benchmarking, rust, sqlite]
---

# Performance Profiling

## When to Use
Use when asked to speed something up, when a command feels slow, or before
claiming an optimization works. Also use when a loop, query or render path
grows with data size.

## Procedure
1. **Write the baseline down.** State the workload and the number: wall time,
   allocations, rows scanned or frames rendered. Without a number there is
   nothing to improve and nothing to prove.
2. **Reproduce with a fixed input.** Prefer a benchmark or a seeded fixture over
   production data. Run it at least three times; report the median, not the
   best run. Note the machine, build profile and toolchain.
3. **Find the hot path before editing.** Rust: `cargo build --release` with
   debug symbols, then `perf record`/`perf report` on Linux, `samply` or
   Instruments elsewhere; `cargo flamegraph` when available. For async code,
   check whether the time is CPU or waiting on I/O — a faster loop does not help
   a blocked socket.
4. **Check the data layer.** For SQLite, run `EXPLAIN QUERY PLAN`; an index or
   a `json_extract` aggregate can replace a full scan plus per-row parsing.
   Batch writes in one transaction. Never add an index without measuring the
   write cost.
5. **Check the render layer.** Terminal and UI code often rebuilds every line
   on every keystroke. Cache derived output keyed by a revision counter and the
   available width; invalidate on content change only.
6. **Change one thing.** Re-run the same benchmark and compare medians. If the
   gain is inside noise, say so and keep the simpler code. Record the before and
   after numbers in the commit message or docs.
7. **Guard the win.** Add a test that fails if the regression returns when it is
   cheap (a query count, a bound on work, a snapshot of the derived cache key).
   Performance tests that depend on wall time belong in a separate, ignored
   suite.
8. **Report honestly.** "Measured 1.8 s → 0.4 s on this fixture" beats "much
   faster". If you only compiled it, say that.

## Pitfalls
- `--release` matters: debug builds mislead by 10x or more.
- The first run includes disk cache and JIT warmup; discard it.
- Optimizing an allocation that runs once is noise; find the loop.
- Caching adds invalidation bugs. Prefer caching pure projections with an
  explicit revision, never mutable state.
- On Termux and small containers, memory pressure can dominate: measure peak RSS
  as well as time.
