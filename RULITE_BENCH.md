# Optional rullite snapshot backend — bench report

**Status: experimental, opt-in (`--features rulite-snapshot`).
SQLite remains the storage engine, the write path, and the
default for every query. Nothing in this change alters existing
behaviour when the feature is off.**

## What was added

- `src/rulite_snapshot.rs` — loads a one-time columnar snapshot of
  the `metrics` table (timestamp / metric_key_id / value as
  parallel `f64` columns) through the crate's existing diesel
  connection (no second SQLite binding is linked) and answers
  summary analytics with the `rulite-kernels` single-pass kernels
  from [rullite](https://github.com/AIKitLLC/rul-sqlite):
  per-key COUNT/SUM/AVG/MIN/MAX, per-key window averages, and the
  export materialisation (join + timestamp order, checksum form).
- `MetricsDb::rulite_snapshot()` — the integration point.
- `examples/rulite_bench.rs` — the bench harness below.

Out of scope (stays on SQLite, by design): recorder writes,
retention/DELETE maintenance (subqueries + pragmas), signpost
session detection, per-key row retrieval (`metrics_for_key`).

## Bench discipline

Exact-equality gate **before** timing: the same statements run on
SQLite (diesel, this crate's stack) and on the snapshot; counts,
sums, averages, min/max and the export checksum must match
bit-exactly (dataset uses integer values, exact in f64 in any
order, partial sums < 2^53). Dataset: 1,000,000 metric rows,
24 keys, timestamps 0.05 s apart (monotonic with row id, as in
real metrics streams — disclosed because the export ordering pass
benefits from it). Medians of 7 runs. Machine: a shared sandbox
VM (1.5 vCPU class) with other tenants active — absolute numbers
carry contention variance, so three full runs are reported.

## Results (1M rows, medians of 7, ms)

| Workload | SQLite run 1 / 2 / 3 | rullite run 1 / 2 / 3 | Speedup range |
|---|---|---|---|
| Snapshot load (one-time) | — | 1307 / 887 / 1223 | — |
| B1 summary by key (GROUP BY all) | 5796 / 2517 / 2502 | 205 / 99 / 101 | **24.9–28.3×** |
| B2 window avg per key (20% window) | 202 / 319 / 238 | 10.3 / 18.8 / 16.4 | **14.5–19.5×** |
| B3 export materialisation (join + ORDER BY timestamp) | 1327 / 813 / 603 | 2.9 / 6.1 / 3.0 | **134–452×** |

Exact-equality gate: **PASS** in all three runs (B1, B2, B3).

Reading the numbers honestly:

- The snapshot load (~0.9–1.3 s at 1M rows) is a real cost. It
  pays off after ~1 B1-shaped query, but for a single small query
  SQLite is the right tool — which is why SQLite stays default.
- B3's rullite figure is dominated by an adaptive sort over
  timestamp-monotonic data; treat the low end of the range as the
  conservative claim.
- These are scan/aggregate shapes — rullite's home terrain.
  Point lookups and writes were not measured because they are not
  part of the proposal; they stay on SQLite.

Reproduce: `cargo run --release --example rulite_bench --features rulite-snapshot -- 1000000`
