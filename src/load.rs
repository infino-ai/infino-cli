//! `load` and `sync`: Infino Cloud loads, where the service reads files from a
//! bucket or the database's own storage and writes them into a table. Every
//! answer is printed as the service's JSON.

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use infino::{
    Connection,
    hosted::{LoadEmbed, LoadFormat, LoadFts, LoadRequest, LoadSource},
};
use serde::Serialize;
use serde_json::Value;

/// `infino load [flags]` starts a load; `infino load <subcommand>` follows one.
#[derive(Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct LoadArgs {
    #[command(subcommand)]
    pub command: Option<LoadCommand>,
    #[command(flatten)]
    pub start: StartArgs,
}

#[derive(Subcommand)]
pub enum LoadCommand {
    /// Where a table's load stands: state, request, progress and usage.
    Status {
        /// Table name.
        table: String,
    },
    /// Cancel a table's running load, or clear the record of one that has
    /// ended so the table can be loaded again. Rows already written stay.
    Cancel {
        /// Table name.
        table: String,
    },
    /// Where the plan of a load that named no table stands, and the tables
    /// it found.
    PlanStatus {
        /// The plan id `load` answered with.
        plan: String,
    },
}

/// The fields of a load request. Unset fields take the service's defaults.
#[derive(Args, Default)]
pub struct StartArgs {
    /// Your own bucket to read from, on the same cloud as the service. With
    /// `--prefix`, the key prefix under it.
    #[arg(long)]
    pub bucket: Option<String>,
    /// Key prefix the files sit under. Alone, a prefix in the database's own
    /// storage.
    #[arg(long)]
    pub prefix: Option<String>,
    /// Table to load. Unset, one table is loaded per folder under the source.
    #[arg(long)]
    pub table: Option<String>,
    /// Format of the source files (Parquet when unset).
    #[arg(long, value_parser = ["parquet", "orc", "ndjson", "csv", "iceberg", "delta", "elasticsearch_snapshot", "auto"])]
    pub format: Option<String>,
    /// Full-text index to build, as `COL` or `COL:ANALYZER` (repeatable).
    /// Every text column when unset.
    #[arg(long, value_name = "COL[:ANALYZER]")]
    pub fts: Vec<String>,
    /// Build no text index.
    #[arg(long, conflicts_with = "fts")]
    pub no_fts: bool,
    /// Embedding column to build from text columns, as `COL:SRC1,SRC2`.
    #[arg(long, value_name = "COL:SRC1,SRC2")]
    pub embed: Option<String>,
    /// Build no embedding column.
    #[arg(long, conflicts_with = "embed")]
    pub no_embed: bool,
    /// How a column of JSON documents is stored: `promote` gives every field
    /// its own column; `paths` keeps the documents column, indexed by path.
    #[arg(long, value_parser = ["promote", "paths"])]
    pub json_mode: Option<String>,
    /// What to do when the table exists.
    #[arg(long, value_parser = ["refuse", "append", "replace"])]
    pub if_exists: Option<String>,
    /// Make every check the load is accepted by and write nothing.
    #[arg(long)]
    pub dry_run: bool,
}

/// The request the flags describe.
pub fn request(args: &StartArgs) -> Result<LoadRequest> {
    let source = match (&args.bucket, &args.prefix) {
        (Some(bucket), prefix) => LoadSource::bucket(bucket, prefix.as_deref().unwrap_or("")),
        (None, Some(prefix)) => LoadSource::prefix(prefix),
        (None, None) => bail!("load needs a source: pass --bucket (and --prefix) or --prefix"),
    };
    let mut req = LoadRequest::new(source);
    if let Some(table) = &args.table {
        req = req.with_table(table.as_str());
    }
    if let Some(format) = &args.format {
        req = req.with_format(LoadFormat::new(format.as_str()));
    }
    if !args.fts.is_empty() {
        let fts = args
            .fts
            .iter()
            .map(|spec| match spec.split_once(':') {
                Some((column, analyzer)) => LoadFts::new(column).with_analyzer(analyzer),
                None => LoadFts::new(spec.as_str()),
            })
            .collect::<Vec<_>>();
        req = req.with_fts(fts);
    }
    if args.no_fts {
        req = req.with_no_fts(true);
    }
    if let Some(spec) = &args.embed {
        let (column, sources) = spec
            .split_once(':')
            .with_context(|| format!("--embed must be COL:SRC1,SRC2, got `{spec}`"))?;
        let sources: Vec<&str> = sources.split(',').filter(|s| !s.is_empty()).collect();
        if column.is_empty() || sources.is_empty() {
            bail!("--embed must be COL:SRC1,SRC2, got `{spec}`");
        }
        req = req.with_embed(LoadEmbed::new(column, sources));
    }
    if args.no_embed {
        req = req.with_no_embed(true);
    }
    if let Some(mode) = &args.json_mode {
        // Not a named field of the 1.4 request type; the service reads it
        // from the request body all the same.
        req.extra
            .insert("json_mode".into(), Value::String(mode.clone()));
    }
    if let Some(policy) = &args.if_exists {
        req = req.with_if_exists(policy.as_str());
    }
    if args.dry_run {
        req = req.with_dry_run(true);
    }
    Ok(req)
}

/// Refuse a command that only Infino Cloud serves, before connecting.
pub fn require_cloud(command: &str, hosted: bool) -> Result<()> {
    if !hosted {
        bail!(
            "{command} needs an Infino Cloud database URI (--uri https://<host>/<database>); \
             to load local files use `table create` or `row insert`"
        );
    }
    Ok(())
}

/// The question to confirm before a load that would replace a table: a real
/// (not dry-run) `load --if-exists replace`. `None` for anything else.
pub fn replace_question(args: &LoadArgs) -> Option<String> {
    let start = &args.start;
    if args.command.is_some() || start.dry_run || start.if_exists.as_deref() != Some("replace") {
        return None;
    }
    Some(match &start.table {
        Some(table) => format!("Replace table `{table}` with this load?"),
        None => "Replace every table this load writes?".to_owned(),
    })
}

/// Run a `load` command against a hosted connection.
pub fn run(conn: &Connection, args: &LoadArgs) -> Result<()> {
    match &args.command {
        None => print(&conn.load(&request(&args.start)?).context("load failed")?),
        Some(LoadCommand::Status { table }) => print(
            &conn
                .load_status(table)
                .with_context(|| format!("load status of `{table}`"))?,
        ),
        Some(LoadCommand::PlanStatus { plan }) => print(
            &conn
                .load_plan_status(plan)
                .with_context(|| format!("status of load plan `{plan}`"))?,
        ),
        Some(LoadCommand::Cancel { table }) => {
            match conn
                .cancel_load(table)
                .with_context(|| format!("cancelling the load of `{table}`"))?
            {
                Some(load) => print(&load),
                None => {
                    println!("cleared the load record for `{table}`");
                    Ok(())
                }
            }
        }
    }
}

/// `infino sync TABLE`: bring a table loaded with sync back in line now.
pub fn sync(conn: &Connection, table: &str, dry_run: bool) -> Result<()> {
    print(
        &conn
            .sync(table, dry_run)
            .with_context(|| format!("syncing `{table}`"))?,
    )
}

fn print(answer: &impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(answer)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn args(f: impl FnOnce(&mut StartArgs)) -> StartArgs {
        let mut a = StartArgs::default();
        f(&mut a);
        a
    }

    fn body(a: &StartArgs) -> Value {
        serde_json::to_value(request(a).expect("request")).expect("json")
    }

    #[test]
    fn only_a_real_replace_load_asks_first() {
        let load = |f: fn(&mut StartArgs)| LoadArgs {
            command: None,
            start: args(f),
        };
        let replace = load(|a| {
            a.if_exists = Some("replace".into());
            a.table = Some("tickets".into());
        });
        assert_eq!(
            replace_question(&replace).as_deref(),
            Some("Replace table `tickets` with this load?")
        );
        let every = load(|a| a.if_exists = Some("replace".into()));
        assert!(replace_question(&every).unwrap().contains("every table"));
        let dry = load(|a| {
            a.if_exists = Some("replace".into());
            a.dry_run = true;
        });
        assert_eq!(replace_question(&dry), None);
        assert_eq!(
            replace_question(&load(|a| a.if_exists = Some("append".into()))),
            None
        );
        assert_eq!(replace_question(&load(|_| {})), None);
    }

    #[test]
    fn every_flag_lands_in_the_request_body() {
        let a = args(|a| {
            a.bucket = Some("exports".into());
            a.prefix = Some("tickets/2026/".into());
            a.table = Some("tickets".into());
            a.format = Some("ndjson".into());
            a.fts = vec!["body".into(), "host:keyword".into()];
            a.embed = Some("vec:title,body".into());
            a.json_mode = Some("paths".into());
            a.if_exists = Some("append".into());
            a.dry_run = true;
        });
        assert_eq!(
            body(&a),
            json!({
                "source": {"kind": "bucket", "bucket": "exports", "prefix": "tickets/2026/"},
                "table": "tickets",
                "format": "ndjson",
                "fts": [{"column": "body"}, {"column": "host", "analyzer": "keyword"}],
                "embed": {"column": "vec", "source": ["title", "body"]},
                "json_mode": "paths",
                "if_exists": "append",
                "dry_run": true,
            })
        );
    }

    #[test]
    fn a_prefix_alone_reads_the_database_storage() {
        let a = args(|a| {
            a.prefix = Some("staged/".into());
            a.no_fts = true;
            a.no_embed = true;
        });
        assert_eq!(
            body(&a),
            json!({
                "source": {"kind": "prefix", "prefix": "staged/"},
                "no_fts": true,
                "no_embed": true,
            })
        );
    }

    #[test]
    fn a_source_is_required_and_embed_must_name_its_sources() {
        let err = request(&StartArgs::default()).expect_err("no source");
        assert!(err.to_string().contains("--bucket"), "{err}");
        for bad in ["vec", "vec:", ":body"] {
            let a = args(|a| {
                a.prefix = Some("p".into());
                a.embed = Some(bad.into());
            });
            let err = request(&a).expect_err(bad);
            assert!(err.to_string().contains("COL:SRC1,SRC2"), "{bad}: {err}");
        }
    }

    fn parse(argv: &[&str]) -> Result<crate::Cli, clap::Error> {
        clap::Parser::try_parse_from(std::iter::once("infino").chain(argv.iter().copied()))
    }

    #[test]
    fn load_start_flags_and_subcommands_parse() {
        let cli = parse(&[
            "load",
            "--bucket",
            "b",
            "--prefix",
            "p/",
            "--table",
            "t",
            "--format",
            "csv",
            "--fts",
            "body",
            "--embed",
            "v:body",
            "--json-mode",
            "promote",
            "--if-exists",
            "refuse",
            "--dry-run",
        ])
        .expect("parse");
        let crate::Command::Load(LoadArgs {
            command: None,
            start,
        }) = cli.command
        else {
            panic!("not load");
        };
        assert_eq!(start.bucket.as_deref(), Some("b"));
        assert_eq!(start.format.as_deref(), Some("csv"));
        assert!(start.dry_run);

        for (argv, want) in [
            (&["load", "status", "t"][..], "status"),
            (&["load", "cancel", "t"][..], "cancel"),
            (&["load", "plan-status", "plan-1"][..], "plan-status"),
        ] {
            let crate::Command::Load(LoadArgs {
                command: Some(cmd), ..
            }) = parse(argv).expect(want).command
            else {
                panic!("{want}: not a load subcommand");
            };
            let got = match cmd {
                LoadCommand::Status { .. } => "status",
                LoadCommand::Cancel { .. } => "cancel",
                LoadCommand::PlanStatus { .. } => "plan-status",
            };
            assert_eq!(got, want);
        }

        let crate::Command::Sync { table, dry_run } =
            parse(&["sync", "t", "--dry-run"]).expect("sync").command
        else {
            panic!("not sync");
        };
        assert_eq!((table.as_str(), dry_run), ("t", true));

        for bad in [
            &["load", "--prefix", "p", "--json-mode", "flat"][..],
            &["load", "--prefix", "p", "--if-exists", "merge"][..],
            &["load", "--prefix", "p", "--format", "xml"][..],
            &["load", "--prefix", "p", "--fts", "a", "--no-fts"][..],
            &["load", "--prefix", "p", "status", "t"][..],
        ] {
            assert!(parse(bad).is_err(), "{bad:?} should not parse");
        }
    }

    #[test]
    fn load_and_sync_refuse_a_local_uri_before_connecting() {
        for argv in [
            &["--uri", "file:///nonexistent", "load", "--prefix", "p"][..],
            &["--uri", "memory://", "load", "status", "t"][..],
            &["--uri", "s3://bucket/db", "sync", "t"][..],
            &["load", "--prefix", "p"][..],
        ] {
            let mut cli = parse(argv).expect("parse");
            if !argv.contains(&"--uri") {
                cli.uri = None;
            }
            let err = crate::run(cli).expect_err("local");
            assert!(
                err.to_string()
                    .contains("needs an Infino Cloud database URI"),
                "{argv:?}: {err}"
            );
        }
    }

    #[test]
    fn local_targets_are_refused() {
        let err = require_cloud("load", false).expect_err("local");
        assert!(
            err.to_string()
                .contains("load needs an Infino Cloud database URI"),
            "{err}"
        );
        assert!(require_cloud("load", true).is_ok());
    }
}
