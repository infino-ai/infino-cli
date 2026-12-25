//! `table staleness` and `table reindex`: report and repair superfile indexes
//! an older engine wrote. Each report is rendered as rows, so `--output json`
//! and `--output csv` work the same as they do for a query.

use std::sync::Arc;

use anyhow::{Context, Result};
use arrow::array::{ArrayRef, BooleanArray, RecordBatch, StringArray, UInt64Array};
use clap::ValueEnum;
use infino::{
    PlannedRepair, ReindexMode, ReindexOptions, ReindexReport, StalenessReport, Supertable,
};

/// How much a reindex repairs. Mirrors the engine's `ReindexMode`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum Mode {
    /// The cheapest repair that makes each superfile current.
    #[default]
    Auto,
    /// Bring the on-disk layout current, keeping terms.
    Rewrite,
    /// Re-analyze stored text to rebuild terms (expensive).
    Reanalyze,
}

/// The engine options for `mode` and an optional seal-takeover age.
pub fn options(mode: Mode, stale_seal_timeout_ms: Option<u64>) -> ReindexOptions {
    let mode = match mode {
        Mode::Auto => ReindexMode::Auto,
        Mode::Rewrite => ReindexMode::Rewrite,
        Mode::Reanalyze => ReindexMode::Reanalyze,
    };
    let opts = ReindexOptions::default().with_mode(mode);
    match stale_seal_timeout_ms {
        Some(ms) => opts.with_stale_seal_timeout_ms(ms),
        None => opts,
    }
}

/// `table staleness`: what a reindex would find to do.
pub fn staleness(table: &Supertable, name: &str) -> Result<RecordBatch> {
    let report = table
        .index_staleness(&ReindexOptions::default())
        .with_context(|| format!("checking index staleness of `{name}`"))?;
    staleness_row(&report)
}

/// `table reindex --plan`: the superfiles a reindex would repair, and how.
pub fn plan(table: &Supertable, name: &str, opts: &ReindexOptions) -> Result<RecordBatch> {
    let plan = table
        .reindex_plan(opts)
        .with_context(|| format!("planning a reindex of `{name}`"))?;
    plan_rows(&plan)
}

/// `table reindex`: repair the stale superfiles and report what was done.
pub fn reindex(table: &Supertable, name: &str, opts: &ReindexOptions) -> Result<RecordBatch> {
    let report = table
        .reindex(opts)
        .with_context(|| format!("reindexing `{name}`"))?;
    report_row(&report)
}

fn staleness_row(r: &StalenessReport) -> Result<RecordBatch> {
    batch(vec![
        (
            "current",
            Arc::new(BooleanArray::from(vec![r.is_current()])),
        ),
        ("superfiles", count(r.superfiles as u64)),
        ("needing_rewrite", count(r.needing_rewrite as u64)),
        ("awaiting_reanalysis", count(r.awaiting_reanalysis as u64)),
        ("bytes_to_rewrite", count(r.bytes_to_rewrite)),
        (
            "unrepairable_columns",
            text(r.unrepairable_columns.join(",")),
        ),
        ("inconsistent_footers", text(join(&r.inconsistent_footers))),
    ])
}

fn report_row(r: &ReindexReport) -> Result<RecordBatch> {
    batch(vec![
        ("rewritten", count(r.rewritten as u64)),
        ("already_current", count(r.already_current as u64)),
        ("awaiting_reanalysis", count(r.awaiting_reanalysis as u64)),
        ("held_by_another_run", count(r.held_by_another_run as u64)),
        (
            "unrepairable_columns",
            text(r.unrepairable_columns.join(",")),
        ),
        ("inconsistent_footers", text(join(&r.inconsistent_footers))),
    ])
}

fn plan_rows(plan: &[PlannedRepair]) -> Result<RecordBatch> {
    let ids: Vec<String> = plan.iter().map(|p| p.superfile_id.to_string()).collect();
    let modes: Vec<&str> = plan.iter().map(|p| mode_name(p.mode)).collect();
    let bytes: Vec<u64> = plan.iter().map(|p| p.live_bytes).collect();
    batch(vec![
        ("superfile_id", Arc::new(StringArray::from(ids))),
        ("mode", Arc::new(StringArray::from(modes))),
        ("live_bytes", Arc::new(UInt64Array::from(bytes))),
    ])
}

fn mode_name(mode: ReindexMode) -> &'static str {
    match mode {
        ReindexMode::Rewrite => "rewrite",
        ReindexMode::Reanalyze => "reanalyze",
        _ => "auto",
    }
}

fn join(ids: &[impl ToString]) -> String {
    ids.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

fn count(n: u64) -> ArrayRef {
    Arc::new(UInt64Array::from(vec![n]))
}

fn text(s: String) -> ArrayRef {
    Arc::new(StringArray::from(vec![s]))
}

fn batch(columns: Vec<(&str, ArrayRef)>) -> Result<RecordBatch> {
    Ok(RecordBatch::try_from_iter(columns)?)
}

#[cfg(test)]
mod tests {
    use arrow::array::{AsArray, Int64Array};
    use arrow::datatypes::{DataType, Field, Schema, UInt64Type};
    use infino::{ConnectOptions, IndexSpec, connect_with};

    use super::*;

    /// A file-backed table with one superfile. Reindex needs durable storage,
    /// so `memory://` would be refused.
    fn small_table(dir: &std::path::Path) -> Supertable {
        let conn = connect_with(format!("file://{}", dir.display()), ConnectOptions::new())
            .expect("connect");
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("body", DataType::LargeUtf8, false),
        ]));
        let table = conn
            .create_table("docs", schema.clone(), IndexSpec::new().fts("body"))
            .expect("create");
        let rows = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int64Array::from(vec![1, 2])),
                Arc::new(arrow::array::LargeStringArray::from(vec!["a b", "c d"])),
            ],
        )
        .expect("rows");
        table.append(&rows, None).expect("append");
        table
    }

    fn scratch_dir() -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("infino-cli-reindex-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    fn u64_at(batch: &RecordBatch, column: &str) -> u64 {
        batch
            .column_by_name(column)
            .expect(column)
            .as_primitive::<UInt64Type>()
            .value(0)
    }

    #[test]
    fn a_fresh_table_is_current_and_a_reindex_does_nothing() {
        let dir = scratch_dir();
        let table = small_table(&dir);

        let report = staleness(&table, "docs").expect("staleness");
        assert!(
            report
                .column_by_name("current")
                .expect("current")
                .as_boolean()
                .value(0)
        );
        assert!(u64_at(&report, "superfiles") >= 1);
        assert_eq!(u64_at(&report, "needing_rewrite"), 0);
        assert_eq!(u64_at(&report, "awaiting_reanalysis"), 0);

        for mode in [Mode::Auto, Mode::Rewrite, Mode::Reanalyze] {
            let opts = options(mode, None);
            assert_eq!(plan(&table, "docs", &opts).expect("plan").num_rows(), 0);
            let done = reindex(&table, "docs", &opts).expect("reindex");
            assert_eq!(u64_at(&done, "rewritten"), 0, "{mode:?}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn memory_tables_are_refused_with_the_table_named() {
        let conn = connect_with("memory://", ConnectOptions::new()).expect("connect");
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let table = conn
            .create_table("t", schema.clone(), IndexSpec::new())
            .expect("create");
        let err = staleness(&table, "t").expect_err("memory has no storage");
        assert!(format!("{err:#}").contains("`t`"), "{err:#}");
    }

    #[test]
    fn options_carry_mode_and_seal_timeout() {
        let opts = options(Mode::Rewrite, Some(5));
        assert_eq!(opts.mode, ReindexMode::Rewrite);
        assert_eq!(opts.stale_seal_timeout_ms, Some(5));
        assert_eq!(options(Mode::Auto, None), ReindexOptions::default());
    }

    #[test]
    fn an_empty_plan_still_has_its_columns() {
        let empty = plan_rows(&[]).expect("empty");
        assert_eq!(empty.num_rows(), 0);
        assert_eq!(empty.num_columns(), 3);
    }
}
