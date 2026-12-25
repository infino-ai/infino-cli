//! infino — command-line interface for the infino retrieval engine.
//!
//! Each command opens a connection to a storage location (`--uri`) and calls
//! the public `infino` API, mirroring the Node/Python SDK surface. Read and
//! query commands render Arrow rows.

mod confirm;
mod data;
mod errors;
mod load;
mod output;
mod predicate;
mod profile;
mod reindex;
mod schema;
mod search;
mod skills;

use std::{io::stderr, path::PathBuf, process::ExitCode, time::Duration};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use infino::{
    CompactionSettings, ConnectOptions, Connection, GcReport, MutationStats, OptimizeOptions,
    Supertable, connect_with,
};
use tracing_subscriber::EnvFilter;

use crate::{
    confirm::confirm,
    data::Format,
    errors::{Kind, cli_error},
    output::{OutputFormat, render},
    schema::IndexFlags,
    search::{Bm25Args, CountArgs, ExactMatchArgs, HybridArgs, TokenMatchArgs, VectorArgs},
    skills::SkillsCommand,
};

/// Log filter when `RUST_LOG` is unset (quiet by default).
const DEFAULT_LOG_FILTER: &str = "warn";

#[derive(Parser)]
#[command(
    name = "infino",
    version,
    about = "SQL, full-text, and vector search over object storage"
)]
struct Cli {
    /// Storage location: `memory://`, `file://<path>`, `s3://<bucket>/<prefix>`,
    /// `az://<container>/<prefix>`, `gs://<bucket>/<prefix>`, or a hosted
    /// `https://<host>/<database>`. May also be set via `INFINO_URI`.
    #[arg(long, global = true, env = "INFINO_URI")]
    uri: Option<String>,

    /// Storage credential/config as `KEY=VALUE` (repeatable). Keys are
    /// object_store's config strings (`aws_access_key_id`,
    /// `aws_secret_access_key`, `aws_region`, `aws_endpoint`, `aws_allow_http`,
    /// `azure_storage_account_name`, `google_service_account`, …). This mirrors
    /// the `storage_options` map on the Node and Python bindings. Omit for
    /// local backends or ambient cloud identity (IAM role / managed identity).
    #[arg(long = "storage-option", global = true, value_name = "KEY=VALUE")]
    storage_option: Vec<String>,

    /// API key for a hosted (`https://<host>/<database>`) connection, sent as a
    /// bearer credential. Ignored by local backends.
    #[arg(long, global = true, env = "INFINO_API_KEY", hide_env_values = true)]
    api_key: Option<String>,

    /// Saved profile to use (see `infino login`). Defaults to the config
    /// file's `default_profile`. `--api-key` / `INFINO_API_KEY` and `--uri` /
    /// `INFINO_URI` still take precedence over the profile's values.
    #[arg(long, global = true, env = "INFINO_PROFILE")]
    profile: Option<String>,

    /// Probe the storage backend at connect so bad credentials or an
    /// unreachable endpoint fail immediately, not on the first query.
    #[arg(long, global = true)]
    validate: bool,

    /// Output format for row-returning commands.
    #[arg(long, value_enum, global = true, default_value = "table")]
    output: OutputFormat,

    /// With `--output json`, write a string value that holds a JSON object or
    /// array as that object or array instead of an escaped string, at every
    /// depth, so the output pipes straight into `jq`.
    #[arg(long, global = true)]
    expand_json: bool,

    /// Skip the confirmation that `table rm`, `table gc`, `row update` and
    /// `row delete` ask for on a terminal. Runs without a terminal (scripts,
    /// agents, CI) are never asked; `--yes` is the explicit form for them.
    #[arg(long, short = 'y', global = true)]
    yes: bool,

    /// Ingest window size in MiB. Bulk ingest (`create-table` / `ingest`) is
    /// streamed and committed in chunks of about this size, so peak memory is
    /// bounded regardless of input size. Against a hosted (`https://`) target
    /// the window is capped at 100 MiB, which is what the service accepts in
    /// one request; a larger value is reduced rather than rejected.
    #[arg(long, global = true, default_value_t = DEFAULT_BATCH_MB)]
    batch_size_mb: u64,

    /// Local disk-cache directory for durable (non-`memory://`) backends.
    #[arg(long, global = true, env = "INFINO_CACHE_DIR")]
    cache_dir: Option<PathBuf>,

    /// Disable the local disk cache and hold every read superfile resident
    /// in memory for the connection's lifetime. Useful for short-lived
    /// queries against a small dataset; unbounded for large ingests.
    #[arg(long, global = true)]
    no_disk_cache: bool,

    /// Disk-cache byte budget in MiB (per table)
    #[arg(long, global = true)]
    cache_budget_mb: Option<u64>,

    #[command(subcommand)]
    command: Command,
}

fn default_cache_dir() -> PathBuf {
    std::env::temp_dir().join("infino-cli-cache")
}

#[derive(Subcommand)]
enum Command {
    /// Tables: list, create, remove, inspect, and maintain.
    Table {
        #[command(subcommand)]
        command: TableCommand,
    },
    /// Rows within an existing table.
    Row {
        #[command(subcommand)]
        command: RowCommand,
    },
    /// Databases.
    Database {
        #[command(subcommand)]
        command: DatabaseCommand,
    },
    /// Run a SQL query and print the resulting rows.
    Query {
        /// SQL text, e.g. "SELECT * FROM docs LIMIT 10".
        sql: String,
    },
    /// Keyword (BM25) ranked search.
    Bm25Search(Bm25Args),
    /// Vector similarity (kNN) search.
    VectorSearch(VectorArgs),
    /// Hybrid BM25 + vector search, fused with reciprocal-rank fusion.
    HybridSearch(HybridArgs),
    /// Unranked token match over an FTS column.
    TokenMatch(TokenMatchArgs),
    /// Unranked exact-value match.
    ExactMatch(ExactMatchArgs),
    /// Count rows matching a keyword query, without fetching them.
    Count(CountArgs),
    /// Infino Cloud only: load files from a bucket or the database's storage
    /// into a table (`load --bucket ... --table ...`), or follow a load
    /// (`load status`, `load cancel`, `load plan-status`).
    Load(load::LoadArgs),
    /// Infino Cloud only: bring a table loaded with sync back in line with its
    /// source now.
    Sync {
        /// Table name.
        table: String,
        /// Report the files that changed and apply nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Install or check the bundled agent skills (Claude Code / Cursor).
    Skills {
        #[command(subcommand)]
        command: SkillsCommand,
    },
    /// Save an API key (and optional `--uri`) to a profile. Reads the key from
    /// a hidden prompt, or from stdin when piped: `echo $KEY | infino login`.
    Login,
    /// Remove a saved profile and its key.
    Logout,
    /// Show the active profile, where the key came from, and the URI.
    Whoami,

    // Pre-0.6 flat names. Kept so an old invocation names its replacement
    // instead of falling out as an unrecognised subcommand.
    #[command(hide = true)]
    Tables(Renamed),
    #[command(hide = true)]
    CreateTable(Renamed),
    #[command(hide = true)]
    DropTable(Renamed),
    #[command(hide = true)]
    Describe(Renamed),
    #[command(hide = true)]
    Ingest(Renamed),
    #[command(hide = true)]
    Update(Renamed),
    #[command(hide = true)]
    Delete(Renamed),
    #[command(hide = true)]
    Gc(Renamed),
    #[command(hide = true)]
    Optimize(Renamed),
    #[command(hide = true)]
    CreateDatabase(Renamed),
}

/// Swallows whatever followed a renamed command so the error can name the
/// replacement rather than complain about the arguments.
#[derive(Args)]
struct Renamed {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, hide = true)]
    rest: Vec<String>,
}

#[derive(Subcommand)]
enum TableCommand {
    /// List the tables at a storage location.
    Ls,
    /// Create a table and load its initial rows (a table is not durable until
    /// its first commit). Schema + data come from a Parquet file
    /// (`--from-parquet`), or from a YAML schema (`--schema`) plus `--file`.
    Create {
        /// Table name.
        name: String,
        /// Parquet input: infers the schema AND loads it as the initial rows.
        /// Repeatable; each value may be a file, a directory (all `*.parquet`
        /// inside), or a quoted glob (e.g. `'data/*.parquet'`).
        #[arg(long, num_args = 1.., conflicts_with = "schema")]
        from_parquet: Vec<PathBuf>,
        /// YAML schema: a list of `{name, type, nullable?}`, or a map with
        /// that list under `columns:` and an optional `index:` section
        /// (`fts`, `vector`, `range`, `json_paths`). Pair with `--file`. The
        /// index flags add to the `index:` section; a column declared in
        /// both for the same index is refused.
        #[arg(long)]
        schema: Option<PathBuf>,
        /// Initial rows to load (required with `--schema`). Repeatable; `-` or
        /// omitted reads NDJSON from stdin.
        #[arg(long, num_args = 1..)]
        file: Vec<PathBuf>,
        /// Encoding of `--file`.
        #[arg(long, value_enum, default_value = "ndjson")]
        format: Format,
        #[command(flatten)]
        index: IndexFlags,
    },
    /// Remove a table and reclaim its storage.
    ///
    /// Note this removes the whole table. To delete *rows* from a table, use
    /// `delete --where`.
    Rm {
        /// Table name.
        table: String,
        /// Unregister the table from the catalog but leave its bytes on
        /// storage. The default reclaims them.
        #[arg(long)]
        keep_storage: bool,
    },
    /// Show a table's schema.
    Describe {
        /// Table name.
        table: String,
    },
    /// Compact a table.
    Optimize {
        /// Table name.
        table: String,
        /// Cap on the raw input bytes one merge packs, in MB. Not a bound on
        /// the merge's memory. `--max-memory-mb` is the old name and still
        /// works.
        #[arg(long, alias = "max-memory-mb")]
        max_merge_input_mb: Option<u64>,
        /// Only compact superfiles below this fill percent (0–100).
        #[arg(long)]
        min_fill_percent: Option<u8>,
        /// Target merged-superfile size, in MB.
        #[arg(long)]
        target_superfile_size_mb: Option<u64>,
    },
    /// Reclaim orphaned storage objects left by compaction or interrupted
    /// writes. Requires durable storage.
    Gc {
        /// Table name.
        table: String,
        /// Only delete objects older than this many seconds — a safety window
        /// against racing readers or writers.
        #[arg(long, default_value_t = 0.0)]
        older_than_secs: f64,
    },
    /// Report whether any superfile's full-text index was written by an
    /// older engine and what a reindex would cost. Writes nothing. Requires
    /// durable storage.
    Staleness {
        /// Table name.
        table: String,
    },
    /// Repair superfile full-text indexes an older engine wrote. Idempotent;
    /// a current table is left alone. Requires durable storage.
    Reindex {
        /// Table name.
        table: String,
        /// How much to repair: `auto` gives each superfile the cheapest repair
        /// that makes it current, `rewrite` fixes layout only, `reanalyze`
        /// rebuilds terms from stored text.
        #[arg(long, value_enum, default_value = "auto")]
        mode: reindex::Mode,
        /// List the superfiles a reindex would repair, and how, without
        /// rewriting anything.
        #[arg(long)]
        plan: bool,
        /// Take over another run's seal once it is this old, in milliseconds.
        /// Defaults to the table's compaction setting.
        #[arg(long)]
        stale_seal_timeout_ms: Option<u64>,
    },
}

#[derive(Subcommand)]
enum RowCommand {
    /// Append rows from Parquet (`--file`) or NDJSON (`--file` / stdin).
    Insert {
        /// Table name.
        table: String,
        /// Input. Repeatable; each value may be a file, a directory (all
        /// `*.parquet` inside), or a quoted glob. `-` or omitted reads NDJSON
        /// from stdin.
        #[arg(long, num_args = 1..)]
        file: Vec<PathBuf>,
        /// Input encoding.
        #[arg(long, value_enum, default_value = "parquet")]
        format: Format,
    },
    /// Replace rows matching `--where` with the values in `--set-file`.
    Update {
        /// Table name.
        table: String,
        /// SQL predicate selecting rows to replace.
        #[arg(long = "where", value_name = "PREDICATE")]
        predicate: String,
        /// File holding the replacement values.
        #[arg(long)]
        set_file: PathBuf,
        /// Encoding of `--set-file`.
        #[arg(long, value_enum, default_value = "ndjson")]
        set_format: Format,
    },
    /// Delete rows matching `--where`.
    Delete {
        /// Table name.
        table: String,
        /// SQL predicate selecting rows to delete.
        #[arg(long = "where", value_name = "PREDICATE")]
        predicate: String,
    },
}

#[derive(Subcommand)]
enum DatabaseCommand {
    /// Provision the database named in a hosted (`https://<host>/<database>`)
    /// URI. A no-op for local and object-storage backends, which create their
    /// catalog lazily on first write.
    Create,
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG_FILTER)),
        )
        .with_writer(stderr)
        .init();

    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        // Help and version are not errors; clap prints them and exits 0.
        Err(e) if e.use_stderr() && errors::json_requested(std::env::args()) => {
            eprintln!(
                "{}",
                errors::json_error(Kind::Usage, &errors::clap_message(&e))
            );
            return ExitCode::from(Kind::Usage.code());
        }
        Err(e) => e.exit(),
    };
    let json = cli.output == OutputFormat::Json;
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => ExitCode::from(errors::report(&err, json)),
    }
}

fn run(mut cli: Cli) -> Result<()> {
    if cli.expand_json && cli.output != OutputFormat::Json {
        bail!("--expand-json applies to --output json only");
    }
    match cli.command {
        Command::Login => {
            return profile::login(cli.profile.as_deref(), cli.uri.as_deref());
        }
        Command::Logout => return profile::logout(cli.profile.as_deref()),
        _ => {}
    }
    let auth = profile::resolve_for_command(cli.profile.as_deref(), cli.api_key, cli.uri)?;
    if let Command::Whoami = cli.command {
        return profile::whoami(&auth, cli.output == OutputFormat::Json);
    }
    cli.api_key = auth.api_key;
    cli.uri = auth.uri;
    let opts = connect_options(
        &cli.storage_option,
        cli.api_key.as_deref(),
        cli.validate,
        cli.no_disk_cache,
        cli.cache_dir.as_deref(),
        cli.cache_budget_mb,
    )?;
    match cli.command {
        Command::Database {
            command: DatabaseCommand::Create,
        } => {
            let conn = open(&opts, &cli.uri)?;
            conn.create_database()
                .context("failed to create database")?;
            println!("database ready");
        }
        Command::Load(args) => {
            load::require_cloud("load", is_hosted(cli.uri.as_deref()))?;
            if let Some(question) = load::replace_question(&args) {
                confirm(&question, cli.yes)?;
            }
            load::run(&open(&opts, &cli.uri)?, &args)?;
        }
        Command::Sync { table, dry_run } => {
            load::require_cloud("sync", is_hosted(cli.uri.as_deref()))?;
            load::sync(&open(&opts, &cli.uri)?, &table, dry_run)?;
        }
        Command::Table {
            command: TableCommand::Ls,
        } => {
            let conn = open(&opts, &cli.uri)?;
            let names = conn.list_tables().context("failed to list tables")?;
            if names.is_empty() {
                println!("(no tables)");
            }
            for name in names {
                println!("{name}");
            }
        }
        Command::Table {
            command: TableCommand::Describe { table },
        } => {
            let handle = open_table(&opts, &cli.uri, &table)?;
            for field in handle.schema().fields() {
                println!("{}\t{}", field.name(), field.data_type());
            }
        }
        Command::Query { sql } => {
            let conn = open(&opts, &cli.uri)?;
            let batches = conn.query_sql(&sql).context("query failed")?;
            render(cli.output, cli.expand_json, &batches)?;
        }
        Command::Bm25Search(args) => {
            let table = open_table(&opts, &cli.uri, &args.table)?;
            render(cli.output, cli.expand_json, &search::bm25(&table, &args)?)?;
        }
        Command::VectorSearch(args) => {
            let table = open_table(&opts, &cli.uri, &args.table)?;
            render(cli.output, cli.expand_json, &search::vector(&table, &args)?)?;
        }
        Command::HybridSearch(args) => {
            let table = open_table(&opts, &cli.uri, &args.table)?;
            render(cli.output, cli.expand_json, &search::hybrid(&table, &args)?)?;
        }
        Command::TokenMatch(args) => {
            let table = open_table(&opts, &cli.uri, &args.table)?;
            render(
                cli.output,
                cli.expand_json,
                &search::token_match(&table, &args)?,
            )?;
        }
        Command::ExactMatch(args) => {
            let table = open_table(&opts, &cli.uri, &args.table)?;
            render(
                cli.output,
                cli.expand_json,
                &search::exact_match(&table, &args)?,
            )?;
        }
        Command::Count(args) => {
            let table = open_table(&opts, &cli.uri, &args.table)?;
            println!("{}", search::count(&table, &args)?);
        }
        Command::Table {
            command:
                TableCommand::Create {
                    name,
                    from_parquet,
                    schema: schema_path,
                    file,
                    format,
                    index,
                },
        } => {
            // Parse the YAML before connecting so a bad index section fails fast.
            let (yaml_schema, yaml_index) = match schema_path {
                Some(path) => {
                    let (table_schema, index) = schema::schema_from_yaml(&path)?;
                    (Some(table_schema), index)
                }
                None => (None, Default::default()),
            };
            let spec = schema::index_spec(&index, yaml_index)?;
            let conn = open(&opts, &cli.uri)?;
            let window = window_bytes(cli.batch_size_mb, cli.uri.as_deref());

            // Stream rows into the new table in windows so a large input never
            // has to fit in memory. Each window is one append == one commit.
            let appended: u64 = if !from_parquet.is_empty() {
                let files = data::resolve_inputs(&from_parquet)?;
                let table_schema = data::parquet_schema(&files[0])?;
                let handle = conn
                    .create_table(&name, table_schema.clone(), spec)
                    .with_context(|| format!("creating table `{name}`"))?;
                data::stream_parquet(&files, &table_schema, window, |batch| {
                    handle
                        .append(batch, None)
                        .with_context(|| format!("loading initial rows into `{name}`"))
                })?
            } else if let Some(table_schema) = yaml_schema {
                let handle = conn
                    .create_table(&name, table_schema.clone(), spec)
                    .with_context(|| format!("creating table `{name}`"))?;
                match format {
                    Format::Parquet => {
                        let files = data::resolve_inputs(&file)?;
                        data::stream_parquet(&files, &table_schema, window, |batch| {
                            handle
                                .append(batch, None)
                                .with_context(|| format!("loading initial rows into `{name}`"))
                        })?
                    }
                    Format::Ndjson => data::stream_ndjson(&file, table_schema, window, |batch| {
                        handle
                            .append(batch, None)
                            .with_context(|| format!("loading initial rows into `{name}`"))
                    })?,
                }
            } else {
                bail!("provide --from-parquet <input> or --schema <yaml>");
            };

            if appended == 0 {
                bail!("create-table needs at least one row to persist the table");
            }
            println!("created table `{name}` with {appended} rows");
        }
        Command::Row {
            command:
                RowCommand::Insert {
                    table,
                    file,
                    format,
                },
        } => {
            let handle = open_table(&opts, &cli.uri, &table)?;
            let window = window_bytes(cli.batch_size_mb, cli.uri.as_deref());
            let appended = match format {
                Format::Parquet => {
                    let files = data::resolve_inputs(&file)?;
                    data::stream_parquet(&files, &handle.schema(), window, |batch| {
                        handle
                            .append(batch, None)
                            .with_context(|| format!("appending to `{table}`"))
                    })?
                }
                Format::Ndjson => {
                    let schema = handle.schema();
                    data::stream_ndjson(&file, schema, window, |batch| {
                        handle
                            .append(batch, None)
                            .with_context(|| format!("appending to `{table}`"))
                    })?
                }
            };
            println!("ingested {appended} rows into `{table}`");
        }
        Command::Row {
            command:
                RowCommand::Update {
                    table,
                    predicate,
                    set_file,
                    set_format,
                },
        } => {
            let handle = open_table(&opts, &cli.uri, &table)?;
            let expr = predicate::parse(&handle, &predicate)?;
            let rows = data::read_rows(Some(&set_file), set_format, handle.schema())?;
            let batch = data::concat(rows)?;
            confirm(
                &format!("Replace the rows matching `{predicate}` in `{table}`?"),
                cli.yes,
            )?;
            let stats = handle
                .update(expr, &batch)
                .with_context(|| format!("updating `{table}`"))?;
            print_stats(&stats);
        }
        Command::Row {
            command: RowCommand::Delete { table, predicate },
        } => {
            let handle = open_table(&opts, &cli.uri, &table)?;
            let expr = predicate::parse(&handle, &predicate)?;
            confirm(
                &format!("Delete the rows matching `{predicate}` from `{table}`?"),
                cli.yes,
            )?;
            let stats = handle
                .delete(expr)
                .with_context(|| format!("deleting from `{table}`"))?;
            print_stats(&stats);
        }
        Command::Table {
            command:
                TableCommand::Rm {
                    table,
                    keep_storage,
                },
        } => {
            let conn = open(&opts, &cli.uri)?;
            // The engine's drop is idempotent, so a mistyped name would other-
            // wise report success for a table that never existed. On a command
            // whose whole purpose is removing things, that reads as "done".
            let existing = conn.list_tables().context("listing tables")?;
            if !existing.iter().any(|t| t == &table) {
                return Err(cli_error(
                    Kind::NotFound,
                    format!("no table `{table}` at this location"),
                ));
            }
            let question = if keep_storage {
                format!("Remove table `{table}` from the catalog (its storage is kept)?")
            } else {
                format!("Remove table `{table}` and delete its storage?")
            };
            confirm(&question, cli.yes)?;
            conn.drop_table(&table, !keep_storage)
                .with_context(|| format!("dropping table `{table}`"))?;
            if keep_storage {
                println!("dropped table `{table}` (storage kept)");
            } else {
                println!("dropped table `{table}`");
            }
        }
        Command::Table {
            command:
                TableCommand::Gc {
                    table,
                    older_than_secs,
                },
        } => {
            let handle = open_table(&opts, &cli.uri, &table)?;
            confirm(
                &format!(
                    "Delete orphaned storage objects of `{table}` older than {older_than_secs}s?"
                ),
                cli.yes,
            )?;
            let report = handle
                .gc(Duration::from_secs_f64(older_than_secs.max(0.0)))
                .with_context(|| format!("gc on `{table}`"))?;
            print_gc(&report);
        }
        Command::Table {
            command:
                TableCommand::Optimize {
                    table,
                    max_merge_input_mb,
                    min_fill_percent,
                    target_superfile_size_mb,
                },
        } => {
            let handle = open_table(&opts, &cli.uri, &table)?;
            let mut settings = CompactionSettings::default();
            if let Some(value) = max_merge_input_mb {
                settings.max_merge_input_mb = value;
            }
            if let Some(value) = min_fill_percent {
                settings.min_fill_percent = value;
            }
            if let Some(value) = target_superfile_size_mb {
                settings.target_superfile_size_mb = value;
            }
            handle
                .optimize(&OptimizeOptions::compact(settings))
                .with_context(|| format!("optimizing `{table}`"))?;
            println!("optimized `{table}`");
        }
        Command::Table {
            command: TableCommand::Staleness { table },
        } => {
            let handle = open_table(&opts, &cli.uri, &table)?;
            let report = reindex::staleness(&handle, &table)?;
            render(cli.output, cli.expand_json, &[report])?;
        }
        Command::Table {
            command:
                TableCommand::Reindex {
                    table,
                    mode,
                    plan,
                    stale_seal_timeout_ms,
                },
        } => {
            let handle = open_table(&opts, &cli.uri, &table)?;
            let reindex_opts = reindex::options(mode, stale_seal_timeout_ms);
            let rows = if plan {
                reindex::plan(&handle, &table, &reindex_opts)?
            } else {
                reindex::reindex(&handle, &table, &reindex_opts)?
            };
            render(cli.output, cli.expand_json, &[rows])?;
        }
        Command::Skills { command } => skills::run(&command)?,
        Command::Login | Command::Logout | Command::Whoami => unreachable!("handled above"),
        Command::Tables(_) => bail!(renamed("tables", "table ls")),
        Command::CreateTable(_) => bail!(renamed("create-table", "table create")),
        Command::DropTable(_) => bail!(renamed("drop-table", "table rm")),
        Command::Describe(_) => bail!(renamed("describe", "table describe")),
        Command::Ingest(_) => bail!(renamed("ingest", "row insert")),
        Command::Update(_) => bail!(renamed("update", "row update")),
        Command::Delete(_) => bail!(renamed("delete", "row delete")),
        Command::Gc(_) => bail!(renamed("gc", "table gc")),
        Command::Optimize(_) => bail!(renamed("optimize", "table optimize")),
        Command::CreateDatabase(_) => bail!(renamed("create-database", "database create")),
    }
    Ok(())
}

/// Open a connection to the storage location, or explain how to provide one.
fn open(opts: &ConnectOptions, uri: &Option<String>) -> Result<Connection> {
    let uri = uri
        .as_deref()
        .context("no storage location — pass --uri or set INFINO_URI (e.g. file://./data)")?;
    connect_with(uri, opts.clone()).with_context(|| format!("could not open storage at `{uri}`"))
}

/// Open a table handle at the storage location.
fn open_table(opts: &ConnectOptions, uri: &Option<String>, table: &str) -> Result<Supertable> {
    open(opts, uri)?
        .open_table(table)
        .with_context(|| format!("failed to open table `{table}`"))
}

/// Build [`ConnectOptions`] from the `--storage-option KEY=VALUE` flags.
///
/// This is the CLI's analog of the `storage_options` map on the Node
/// (`connect(uri, { storageOptions })`) and Python
/// (`connect(uri, storage_options=...)`) bindings: credentials, region, and
/// endpoint are passed explicitly, keyed by `object_store`'s config strings
/// (`aws_*` / `azure_*` / `google_*`). Like the engine and both bindings, the
/// CLI reads no credentials from the environment; an omitted set uses the
/// backend's ambient identity (IAM instance role / managed identity / ADC).
/// An unknown or cross-backend key is rejected by the engine at `connect`.
///
/// The disk cache defaults **on** (`--no-disk-cache` opts out) so a durable
/// backend's read superfiles are bounded on local disk instead of held
/// resident in RAM for the connection's lifetime — `memory://` and hosted
/// (`https://`) backends ignore the cache dir regardless.
fn connect_options(
    overrides: &[String],
    api_key: Option<&str>,
    validate: bool,
    no_disk_cache: bool,
    cache_dir: Option<&std::path::Path>,
    cache_budget_mb: Option<u64>,
) -> Result<ConnectOptions> {
    let mut opts = ConnectOptions::new();
    for kv in overrides {
        let (key, value) = kv
            .split_once('=')
            .with_context(|| format!("--storage-option must be KEY=VALUE, got `{kv}`"))?;
        opts = opts.with_storage_option(key.trim(), value);
    }
    if let Some(key) = api_key {
        opts = opts.with_api_key(key);
    }
    if validate {
        opts = opts.with_validate(true);
    }
    if !no_disk_cache {
        let dir = cache_dir.map_or_else(default_cache_dir, PathBuf::from);
        opts = opts.with_cache_dir(dir);
        if let Some(mb) = cache_budget_mb {
            opts = opts.with_cache_budget_bytes(mb.saturating_mul(1024 * 1024));
        }
    }
    Ok(opts)
}

/// Default ingest window, in MiB. A memory bound rather than a wire limit:
/// bulk ingest streams and commits in windows of about this size, so peak
/// memory does not scale with the input. Local and object-storage targets have
/// no request to exceed, so this applies unreduced there.
const DEFAULT_BATCH_MB: u64 = 256;

/// Largest ingest window used against a hosted target, in MiB.
///
/// The service caps one request body at 128 MiB, and rows are re-encoded before
/// they are sent, so the bytes on the wire exceed the window measured here. 100
/// keeps that margin: a default-sized local window (256) would otherwise be
/// rejected with a 413 the moment the target is hosted, which is a confusing
/// failure for a flag the user never set.
const HOSTED_MAX_BATCH_MB: u64 = 100;

/// Ingest window size in bytes from the `--batch-size-mb` flag (floored at
/// 1 MiB so `0` can't disable windowing).
fn window_bytes(mb: u64, uri: Option<&str>) -> usize {
    let mb = if is_hosted(uri) {
        mb.min(HOSTED_MAX_BATCH_MB)
    } else {
        mb
    };
    (mb.max(1) as usize).saturating_mul(1024 * 1024)
}

/// Whether `uri` names the hosted service rather than local or object storage.
fn is_hosted(uri: Option<&str>) -> bool {
    uri.is_some_and(|u| u.starts_with("https://") || u.starts_with("http://"))
}

/// Message for a command that moved under a noun. Naming the replacement is the
/// whole point: the old name still parses, so the user gets an instruction
/// rather than a list of everything the tool can do.
fn renamed(old: &str, new: &str) -> String {
    format!("`{old}` is now `{new}` (run `infino {new} --help`)")
}

/// Print the row counts a mutation reported.
fn print_stats(stats: &MutationStats) {
    println!(
        "matched {}, tombstoned {}, not found {}",
        stats.matched(),
        stats.n_tombstoned(),
        stats.n_not_found()
    );
}

/// Print the counts a gc sweep reported.
fn print_gc(report: &GcReport) {
    println!(
        "deleted {} objects, freed {} bytes (skipped {} live, {} too new, {} errors)",
        report.objects_deleted,
        report.bytes_freed,
        report.objects_skipped_live,
        report.objects_skipped_too_new,
        report.delete_errors,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: usize = 1024 * 1024;

    #[test]
    fn hosted_window_is_capped_at_the_service_limit() {
        let window = window_bytes(DEFAULT_BATCH_MB, Some("https://api.example/db"));
        assert_eq!(window, HOSTED_MAX_BATCH_MB as usize * MIB);
        assert!(
            window < DEFAULT_BATCH_MB as usize * MIB,
            "the default must be reduced for a hosted target"
        );
    }

    #[test]
    fn hosted_window_below_the_cap_is_left_alone() {
        assert_eq!(window_bytes(16, Some("https://api.example/db")), 16 * MIB);
    }

    #[test]
    fn local_window_is_not_capped() {
        for uri in [Some("s3://bucket/prefix"), Some("./data"), None] {
            assert_eq!(
                window_bytes(DEFAULT_BATCH_MB, uri),
                DEFAULT_BATCH_MB as usize * MIB,
                "a local target has no request to cap: {uri:?}"
            );
        }
    }

    #[test]
    fn zero_is_floored_to_one_mib() {
        assert_eq!(window_bytes(0, None), MIB);
        assert_eq!(window_bytes(0, Some("https://api.example/db")), MIB);
    }

    #[test]
    fn is_hosted_only_for_http_uris() {
        assert!(is_hosted(Some("https://api.example/db")));
        assert!(is_hosted(Some("http://localhost:8080/db")));
        assert!(!is_hosted(Some("s3://bucket/prefix")));
        assert!(!is_hosted(Some("./data")));
        assert!(!is_hosted(None));
    }

    #[test]
    fn no_flags_yields_empty_options_with_default_cache() {
        // With no flags, connect uses ambient identity — no storage options,
        // no api key — but the disk cache still defaults on so a durable
        // backend's reads stay bounded on disk instead of resident in RAM.
        // `ConnectOptions` exposes no getter, so inspect `Debug`.
        let opts = connect_options(&[], None, false, false, None, None).expect("assemble");
        let dbg = format!("{opts:?}");
        assert!(
            dbg.contains("storage_options: {}"),
            "no flags should carry no storage options, got {dbg}"
        );
        assert!(
            dbg.contains("validate: false"),
            "validate should default off, got {dbg}"
        );
        assert!(
            dbg.contains("cache_dir: Some"),
            "disk cache should default on, got {dbg}"
        );
    }

    #[test]
    fn no_disk_cache_flag_disables_the_cache() {
        let opts = connect_options(&[], None, false, true, None, None).expect("assemble");
        let dbg = format!("{opts:?}");
        assert!(
            dbg.contains("cache_dir: None"),
            "--no-disk-cache should disable the cache, got {dbg}"
        );
    }

    #[test]
    fn explicit_cache_dir_and_budget_are_recorded() {
        let dir = std::path::Path::new("/tmp/infino-cache-test");
        let opts = connect_options(&[], None, false, false, Some(dir), Some(64)).expect("assemble");
        let dbg = format!("{opts:?}");
        assert!(
            dbg.contains("infino-cache-test"),
            "explicit cache dir should be recorded, got {dbg}"
        );
        assert!(
            dbg.contains("cache_budget_bytes: Some(67108864)"),
            "cache budget should convert MiB to bytes, got {dbg}"
        );
    }

    #[test]
    fn storage_option_flag_requires_key_value() {
        let err = connect_options(&["not-a-pair".to_string()], None, false, false, None, None)
            .expect_err("malformed --storage-option should error");
        assert!(err.to_string().contains("KEY=VALUE"));
    }

    #[test]
    fn storage_option_flags_are_recorded() {
        let opts = connect_options(
            &[
                "aws_endpoint=http://h:9000".to_string(),
                "aws_region=us-west-1".to_string(),
            ],
            None,
            false,
            false,
            None,
            None,
        )
        .expect("assemble");
        let dbg = format!("{opts:?}");
        assert!(
            dbg.contains("aws_endpoint")
                && dbg.contains("http://h:9000")
                && dbg.contains("us-west-1"),
            "flag values should land in storage options, got {dbg}"
        );
    }

    #[test]
    fn api_key_and_validate_are_recorded() {
        let opts =
            connect_options(&[], Some("sk-test"), true, false, None, None).expect("assemble");
        let dbg = format!("{opts:?}");
        assert!(
            dbg.contains("sk-test") && dbg.contains("validate: true"),
            "api key and validate should be set, got {dbg}"
        );
    }

    #[test]
    fn table_create_takes_every_index_flag() {
        let cli = Cli::try_parse_from([
            "infino",
            "table",
            "create",
            "t",
            "--schema",
            "s.yaml",
            "--fts",
            "body",
            "--fts",
            "doc:json_path",
            "--fts-option",
            "body:bm25=1.2,0.75",
            "--vector",
            "embedding:4:cosine",
            "--range",
            "price",
            "--json-paths",
            "doc:512",
        ])
        .expect("parse");
        let Command::Table {
            command: TableCommand::Create { index, .. },
        } = cli.command
        else {
            panic!("not table create");
        };
        assert_eq!(index.fts, ["body", "doc:json_path"]);
        assert_eq!(index.fts_option, ["body:bm25=1.2,0.75"]);
        assert_eq!(index.vector, ["embedding:4:cosine"]);
        assert_eq!(index.range, ["price"]);
        assert_eq!(index.json_paths, ["doc:512"]);
    }

    #[test]
    fn table_reindex_parses_mode_plan_and_seal_timeout() {
        let cli = Cli::try_parse_from([
            "infino",
            "table",
            "reindex",
            "docs",
            "--mode",
            "rewrite",
            "--plan",
            "--stale-seal-timeout-ms",
            "1000",
        ])
        .expect("parse");
        let Command::Table {
            command:
                TableCommand::Reindex {
                    table,
                    mode,
                    plan,
                    stale_seal_timeout_ms,
                },
        } = cli.command
        else {
            panic!("not table reindex");
        };
        assert_eq!(table, "docs");
        assert_eq!(mode, reindex::Mode::Rewrite);
        assert!(plan);
        assert_eq!(stale_seal_timeout_ms, Some(1000));

        let Command::Table {
            command: TableCommand::Reindex { mode, plan, .. },
        } = Cli::try_parse_from(["infino", "table", "reindex", "docs"])
            .expect("parse")
            .command
        else {
            panic!("not table reindex");
        };
        assert_eq!(mode, reindex::Mode::Auto);
        assert!(!plan);
        assert!(
            Cli::try_parse_from(["infino", "table", "reindex", "docs", "--mode", "x"]).is_err()
        );
        assert!(Cli::try_parse_from(["infino", "table", "staleness", "docs"]).is_ok());
    }
}
