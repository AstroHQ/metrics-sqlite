//! Bench: SQLite (diesel, as this crate uses it) vs the optional
//! rullite snapshot backend, on this crate's own analytics shapes.
//!
//! Run with:
//!   cargo run --release --example rulite_bench --features rulite-snapshot
//!
//! Discipline (from the rullite project): the exact-equality gate
//! runs FIRST, on integer-valued data whose f64 sums are exact
//! (< 2^53) in any order. If any result differs, the bench aborts
//! before printing a single timing. Timings are medians of repeated
//! runs on one machine; the snapshot load time is reported
//! separately and never hidden inside the query times.

use std::time::Instant;

use diesel::prelude::*;
use diesel::sql_types::{BigInt, Double};
use metrics_sqlite::MetricsDb;

#[derive(QueryableByName, Debug, Clone, PartialEq)]
struct AggRow {
    #[diesel(sql_type = BigInt)]
    metric_key_id: i64,
    #[diesel(sql_type = BigInt)]
    c: i64,
    #[diesel(sql_type = Double)]
    s: f64,
    #[diesel(sql_type = Double)]
    a: f64,
    #[diesel(sql_type = Double)]
    mn: f64,
    #[diesel(sql_type = Double)]
    mx: f64,
}

#[derive(QueryableByName, Debug, Clone, PartialEq)]
struct WinRow {
    #[diesel(sql_type = BigInt)]
    metric_key_id: i64,
    #[diesel(sql_type = BigInt)]
    c: i64,
    #[diesel(sql_type = Double)]
    a: f64,
}

#[derive(QueryableByName, Debug)]
struct ExportRow {
    #[diesel(sql_type = Double)]
    value: f64,
    #[diesel(sql_type = BigInt)]
    metric_key_id: i64,
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn main() -> anyhow::Result<()> {
    let rows: i64 = std::env::args()
        .nth(1)
        .map(|s| s.parse().expect("rows"))
        .unwrap_or(1_000_000);
    let runs = 7usize;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("bench.db");
    let path_str = path.to_str().unwrap().to_string();

    // --- dataset: same schema as the crate's migrations, integer
    // values (exact in f64), 24 keys, timestamps 0.05s apart.
    {
        let mut conn = SqliteConnection::establish(&path_str)?;
        diesel::sql_query("CREATE TABLE metrics (id integer NOT NULL primary key autoincrement, timestamp real NOT NULL, metric_key_id integer NOT NULL, value integer NOT NULL)").execute(&mut conn)?;
        diesel::sql_query("CREATE INDEX metrics_timestamp_idx ON metrics (timestamp)").execute(&mut conn)?;
        diesel::sql_query("CREATE INDEX metrics_key_id_idx ON metrics (metric_key_id)").execute(&mut conn)?;
        diesel::sql_query("CREATE TABLE metric_keys (id integer NOT NULL primary key autoincrement, key text NOT NULL, unit text, description text)").execute(&mut conn)?;
        // Mark the crate's migrations as already applied (the DDL
        // above is their final state) so MetricsDb::new does not
        // try to re-run them over this hand-built schema.
        diesel::sql_query("CREATE TABLE __diesel_schema_migrations (version varchar(50) NOT NULL PRIMARY KEY, run_on timestamp NOT NULL DEFAULT CURRENT_TIMESTAMP)").execute(&mut conn)?;
        diesel::sql_query("INSERT INTO __diesel_schema_migrations (version) VALUES ('20200811225311'), ('20220119204521')").execute(&mut conn)?;
        for k in 1..=24 {
            diesel::sql_query(format!(
                "INSERT INTO metric_keys (id, key) VALUES ({k}, 'metric.key.{k}')"
            ))
            .execute(&mut conn)?;
        }
        let t_gen = Instant::now();
        diesel::sql_query(format!(
            "INSERT INTO metrics (timestamp, metric_key_id, value) \
             WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x < {rows}) \
             SELECT 1700000000.0 + x * 0.05, (x % 24) + 1, (x * 48271) % 1000 FROM n"
        ))
        .execute(&mut conn)?;
        println!("dataset: {rows} rows, 24 keys, generated in {:?}", t_gen.elapsed());
    }

    let mut conn = SqliteConnection::establish(&path_str)?;
    let (w0, w1) = (1700000000.0 + rows as f64 * 0.05 * 0.4, 1700000000.0 + rows as f64 * 0.05 * 0.6);

    // --- baseline queries (SQLite via diesel, this crate's stack)
    let b1 = |conn: &mut SqliteConnection| -> anyhow::Result<Vec<AggRow>> {
        Ok(diesel::sql_query(
            "SELECT metric_key_id, COUNT(*) AS c, SUM(value) AS s, AVG(value) AS a, \
             MIN(value) AS mn, MAX(value) AS mx FROM metrics GROUP BY metric_key_id \
             ORDER BY metric_key_id",
        )
        .load(conn)?)
    };
    let b2 = |conn: &mut SqliteConnection| -> anyhow::Result<Vec<WinRow>> {
        Ok(diesel::sql_query(format!(
            "SELECT metric_key_id, COUNT(*) AS c, AVG(value) AS a FROM metrics \
             WHERE timestamp >= {w0} AND timestamp <= {w1} GROUP BY metric_key_id \
             ORDER BY metric_key_id"
        ))
        .load(conn)?)
    };
    let b3 = |conn: &mut SqliteConnection| -> anyhow::Result<(usize, f64)> {
        let rows: Vec<ExportRow> = diesel::sql_query(
            "SELECT value, metric_key_id FROM metrics ORDER BY timestamp, id",
        )
        .load(conn)?;
        let mut checksum = 0.0f64;
        for r in &rows {
            checksum += r.value + r.metric_key_id as f64;
        }
        Ok((rows.len(), checksum))
    };

    // --- snapshot load (timed separately, never hidden)
    let mut mdb = MetricsDb::new(&path)?;
    let t_load = Instant::now();
    let snap = mdb.rulite_snapshot()?;
    let load_ms = t_load.elapsed().as_secs_f64() * 1e3;
    assert_eq!(snap.rows(), rows as usize);

    // ================= EXACT-EQUALITY GATE =================
    let base1 = b1(&mut conn)?;
    let snap1 = snap.summary_by_key();
    assert_eq!(base1.len(), snap1.len(), "gate B1: key count differs");
    for (b, (name, s)) in base1.iter().zip(snap1.iter()) {
        assert_eq!(b.c, s.count, "gate B1 {name}: count");
        assert_eq!(b.s, s.sum, "gate B1 {name}: sum");
        assert_eq!(b.a, s.avg().unwrap(), "gate B1 {name}: avg");
        assert_eq!(b.mn, s.min.unwrap(), "gate B1 {name}: min");
        assert_eq!(b.mx, s.max.unwrap(), "gate B1 {name}: max");
    }
    let base2 = b2(&mut conn)?;
    let snap2 = snap.window_summary_by_key(w0, w1);
    assert_eq!(base2.len(), snap2.len(), "gate B2: key count differs");
    for (b, (name, s)) in base2.iter().zip(snap2.iter()) {
        assert_eq!(b.c, s.count, "gate B2 {name}: count");
        assert_eq!(b.a, s.avg().unwrap(), "gate B2 {name}: avg");
    }
    let base3 = b3(&mut conn)?;
    let snap3 = snap.export_checksum();
    assert_eq!(base3, snap3, "gate B3: export checksum differs");
    println!("EXACT-EQUALITY GATE: PASS (B1 summary, B2 window, B3 export materialisation)");

    // ================= TIMING (medians) =================
    let time_it = |mut f: Box<dyn FnMut() -> anyhow::Result<()> + '_>| -> anyhow::Result<f64> {
        f()?; // warmup
        let mut ts = Vec::new();
        for _ in 0..runs {
            let t = Instant::now();
            f()?;
            ts.push(t.elapsed().as_secs_f64() * 1e3);
        }
        Ok(median(ts))
    };
    let t_b1 = time_it(Box::new(|| { b1(&mut conn)?; Ok(()) }))?;
    let t_s1 = time_it(Box::new(|| { snap.summary_by_key(); Ok(()) }))?;
    let t_b2 = time_it(Box::new(|| { b2(&mut conn)?; Ok(()) }))?;
    let t_s2 = time_it(Box::new(|| { snap.window_summary_by_key(w0, w1); Ok(()) }))?;
    let t_b3 = time_it(Box::new(|| { b3(&mut conn)?; Ok(()) }))?;
    let t_s3 = time_it(Box::new(|| { snap.export_checksum(); Ok(()) }))?;

    println!("\nmedian of {runs} runs, ms (snapshot load excluded from query times):");
    println!("  snapshot load (one-time)      : {load_ms:9.3}");
    println!("  B1 summary by key  SQLite     : {t_b1:9.3}");
    println!("  B1 summary by key  rullite    : {t_s1:9.3}   ({:.1}x)", t_b1 / t_s1);
    println!("  B2 window avg/key  SQLite     : {t_b2:9.3}");
    println!("  B2 window avg/key  rullite    : {t_s2:9.3}   ({:.1}x)", t_b2 / t_s2);
    println!("  B3 export materialise SQLite  : {t_b3:9.3}");
    println!("  B3 export materialise rullite : {t_s3:9.3}   ({:.1}x)", t_b3 / t_s3);
    if t_b1 > t_s1 {
        println!(
            "  break-even for B1-shaped queries: snapshot pays off after ~{:.0} queries",
            load_ms / (t_b1 - t_s1)
        );
    }
    Ok(())
}
