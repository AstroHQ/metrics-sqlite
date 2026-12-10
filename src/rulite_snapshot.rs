//! Optional rullite snapshot backend (feature `rulite-snapshot`).
//!
//! EXPERIMENTAL — SQLite remains the storage engine, the write path
//! and the default for every query. This module loads a one-time
//! columnar snapshot of the `metrics` table into RAM (timestamps,
//! metric-key ids and values as parallel `f64` columns, key names in
//! a side table) and answers *summary* analytics over that snapshot
//! with the `rulite-kernels` single-pass kernels from the rullite
//! project (https://github.com/AIKitLLC/rul-sqlite). It exists to
//! measure, on this crate's own workload, where a columnar snapshot
//! beats repeated SQL aggregation over the row store — and where it
//! does not (snapshot load is a real cost, reported separately by
//! the bench example; point lookups and small windows stay better
//! on SQLite).
//!
//! Exactness: counts are exact integers; sums over the f64 values
//! are computed in row-id order on both sides. On integer-valued
//! data (partial sums < 2^53) results are bit-exact vs SQLite —
//! the bench example gates on that before timing anything.

use std::collections::HashMap;

use diesel::prelude::*;
use diesel::sql_types::{BigInt, Double, Text};
use rulite_kernels::{
    agg_over_indices, cmp_eq, cmp_ge, cmp_le, filter_agg_multi, gather_f64, group_by_codes,
    select_indices, AggSet, PredSpec,
};

use crate::Result;

/// One metrics row as loaded by the snapshot query.
#[derive(QueryableByName, Debug)]
struct SnapshotRow {
    #[diesel(sql_type = Double)]
    timestamp: f64,
    #[diesel(sql_type = BigInt)]
    metric_key_id: i64,
    #[diesel(sql_type = Double)]
    value: f64,
}

/// One metric_keys row as loaded by the snapshot query.
#[derive(QueryableByName, Debug)]
struct KeyRow {
    #[diesel(sql_type = BigInt)]
    id: i64,
    #[diesel(sql_type = Text)]
    key: String,
}

/// Columnar snapshot of the whole `metrics` table.
pub struct RuliteSnapshot {
    timestamps: Vec<f64>,
    key_ids: Vec<f64>,
    values: Vec<f64>,
    key_names: HashMap<i64, String>,
}

impl RuliteSnapshot {
    /// Load the snapshot from an open connection (one full scan,
    /// ordered by row id so column order matches SQLite's scan
    /// order for the baseline queries).
    pub fn from_connection(db: &mut SqliteConnection) -> Result<Self> {
        let rows: Vec<SnapshotRow> = diesel::sql_query(
            "SELECT timestamp, metric_key_id, value FROM metrics ORDER BY id",
        )
        .load(db)?;
        let keys: Vec<KeyRow> = diesel::sql_query("SELECT id, key FROM metric_keys")
            .load(db)?;
        let mut timestamps = Vec::with_capacity(rows.len());
        let mut key_ids = Vec::with_capacity(rows.len());
        let mut values = Vec::with_capacity(rows.len());
        for r in &rows {
            timestamps.push(r.timestamp);
            key_ids.push(r.metric_key_id as f64);
            values.push(r.value);
        }
        Ok(RuliteSnapshot {
            timestamps,
            key_ids,
            values,
            key_names: keys.into_iter().map(|k| (k.id, k.key)).collect(),
        })
    }

    /// Number of metric rows in the snapshot.
    pub fn rows(&self) -> usize {
        self.values.len()
    }

    /// Per-key COUNT / SUM / AVG / MIN / MAX over the whole table —
    /// the snapshot equivalent of
    /// `SELECT metric_key_id, COUNT(*), SUM(value), AVG(value),
    /// MIN(value), MAX(value) FROM metrics GROUP BY metric_key_id`.
    pub fn summary_by_key(&self) -> Vec<(String, AggSet)> {
        let grouped = group_by_codes(&self.key_ids, &self.values);
        // group_by_codes yields (code, count, sum); MIN/MAX per key
        // need one more single pass over the columns.
        let mut minmax: HashMap<u32, (f64, f64)> = HashMap::new();
        for (i, &code) in self.key_ids.iter().enumerate() {
            let v = self.values[i];
            let e = minmax.entry(code as u32).or_insert((v, v));
            if v < e.0 {
                e.0 = v;
            }
            if v > e.1 {
                e.1 = v;
            }
        }
        grouped
            .into_iter()
            .map(|(code, count, sum)| {
                let (min, max) = minmax[&code];
                let name = self
                    .key_names
                    .get(&(code as i64))
                    .cloned()
                    .unwrap_or_else(|| format!("key#{code}"));
                (
                    name,
                    AggSet {
                        count,
                        sum,
                        min: Some(min),
                        max: Some(max),
                    },
                )
            })
            .collect()
    }

    /// COUNT / SUM / AVG / MIN / MAX for one key inside a timestamp
    /// window — the snapshot equivalent of the session-window
    /// averages this crate computes from signposts.
    pub fn aggregate_window(&self, key: &str, start: f64, end: f64) -> Option<AggSet> {
        let code = *self.key_names.iter().find(|(_, v)| v.as_str() == key)?.0 as f64;
        let preds = [
            PredSpec { col: &self.key_ids, cmp: cmp_eq, thr: code },
            PredSpec { col: &self.timestamps, cmp: cmp_ge, thr: start },
            PredSpec { col: &self.timestamps, cmp: cmp_le, thr: end },
        ];
        Some(filter_agg_multi(&preds, &self.values))
    }

    /// Per-key COUNT / SUM / AVG inside a timestamp window, as one
    /// selection + one grouped pass (the shape of a dashboard
    /// refresh over a session window).
    pub fn window_summary_by_key(&self, start: f64, end: f64) -> Vec<(String, AggSet)> {
        let preds = [
            PredSpec { col: &self.timestamps, cmp: cmp_ge, thr: start },
            PredSpec { col: &self.timestamps, cmp: cmp_le, thr: end },
        ];
        let idx = select_indices(&preds, self.values.len());
        let keys = gather_f64(&idx, &self.key_ids);
        let vals = gather_f64(&idx, &self.values);
        group_by_codes(&keys, &vals)
            .into_iter()
            .map(|(code, count, sum)| {
                let name = self
                    .key_names
                    .get(&(code as i64))
                    .cloned()
                    .unwrap_or_else(|| format!("key#{code}"));
                (name, AggSet { count, sum, min: None, max: None })
            })
            .collect()
    }

    /// Whole-window aggregate over all keys (sanity companion to
    /// `window_summary_by_key`).
    pub fn window_total(&self, start: f64, end: f64) -> AggSet {
        let preds = [
            PredSpec { col: &self.timestamps, cmp: cmp_ge, thr: start },
            PredSpec { col: &self.timestamps, cmp: cmp_le, thr: end },
        ];
        let idx = select_indices(&preds, self.values.len());
        agg_over_indices(&idx, &self.values)
    }

    /// Export materialisation: (row count, checksum) of the joined
    /// rows in `ORDER BY timestamp, id` order — the compute half of
    /// `export_to_csv` (CSV serialisation itself is identical work
    /// on both paths and is not what this backend changes).
    pub fn export_checksum(&self) -> (usize, f64) {
        let mut order: Vec<u32> = (0..self.values.len() as u32).collect();
        order.sort_by(|&a, &b| {
            self.timestamps[a as usize]
                .partial_cmp(&self.timestamps[b as usize])
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.cmp(&b))
        });
        let mut checksum = 0.0f64;
        for &i in &order {
            checksum += self.values[i as usize] + self.key_ids[i as usize];
        }
        (order.len(), checksum)
    }
}
