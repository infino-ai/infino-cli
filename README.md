# infino CLI

`infino` is the command-line interface to the
[infino](https://github.com/infino-ai/infino) retrieval engine — **SQL,
full-text (BM25), and vector search over a single copy of your data on object
storage**, from your terminal or a coding agent. No server, no daemon.

## Install

```sh
# Homebrew (macOS / Linux)
brew install infino-ai/tap/infino-cli

# npm
npm install -g @infino-ai/infino-cli     # or: npx @infino-ai/infino-cli

# shell installer
curl --proto '=https' --tlsv1.2 -LsSf \
  https://github.com/infino-ai/infino-cli/releases/latest/download/infino-cli-installer.sh | sh

# cargo
cargo install infino-cli
```

All install the `infino` binary. (Or build from source: `cargo build --release`.)

## Quickstart

Every command targets a storage location with `--uri` (or the `INFINO_URI`
environment variable): `memory://`, `file://<path>`, `s3://<bucket>/<prefix>`,
`az://<container>/<prefix>`, `gs://<bucket>/<prefix>`, or a hosted
`https://<host>/<database>`.

```sh
# Create a table and load its first rows (schema from YAML, body full-text indexed)
infino table create docs --uri file://./data --schema schema.yaml --fts body --file seed.ndjson

# Pick an analyzer and options per column, plus range and typed JSON paths
infino table create events --uri file://./data --schema events.yaml --file events.ndjson \
  --fts host:keyword --fts msg --fts-option msg:stemmer=english \
  --fts doc:json_path --json-paths doc --range latency_ms

# Add more rows
infino row insert docs --uri file://./data --file more.ndjson --format ndjson

# Search
infino bm25-search docs body "object storage" -k 10 --uri file://./data
infino query "SELECT id, body FROM docs LIMIT 10" --uri file://./data --output json
```

The same indexes can be declared in the YAML schema instead, under an `index:`
section next to `columns:` (format in
[skills/infino-data/references/SCHEMA.md](skills/infino-data/references/SCHEMA.md)).
Flags add to that section; a column declared in both for the same index is an
error.

## Cloud storage and credentials

Credentials, region, and endpoint are passed with `--storage-option KEY=VALUE`
(repeatable), keyed by [`object_store`](https://docs.rs/object_store)'s config
strings. This is the CLI's equivalent of the `storage_options` map on the Node
(`connect(uri, { storageOptions })`) and Python (`connect(uri,
storage_options=...)`) bindings. As with the engine and the bindings, nothing
is read from `AWS_*` / `AZURE_*` environment variables; omit the options to use
ambient cloud identity (IAM instance role / managed identity / workload-identity
ADC).

Common S3 keys (the same keys work for S3-compatible services like MinIO, Ceph,
and RustFS):

| Key | Purpose |
|---|---|
| `aws_access_key_id` / `aws_secret_access_key` | Static credentials |
| `aws_session_token` | Temporary-credential session token |
| `aws_region` | Signing region |
| `aws_endpoint` | Custom endpoint for a non-AWS S3 service |
| `aws_allow_http` | Set `true` to permit a plain-HTTP endpoint |

A custom `aws_endpoint` automatically switches to path-style addressing, which
is what most S3-compatible servers expect.

```sh
infino table ls --uri s3://my-bucket \
  --storage-option aws_access_key_id=... \
  --storage-option aws_secret_access_key=... \
  --storage-option aws_region=us-east-1 \
  --storage-option aws_endpoint=https://minio.internal:9000 \
  --storage-option aws_allow_http=true
```

Azure uses `azure_storage_account_name` / `azure_storage_account_key`; GCS uses
`google_service_account` (key-file path) or `google_service_account_key`
(inline JSON). `file://` and `memory://` need no credentials.

To see the underlying storage requests when a connection misbehaves, set
`RUST_LOG`:

```sh
RUST_LOG=debug,object_store=trace infino table ls --uri s3://my-bucket
```

## Hosted service

Connect to the Infino hosted service with an `https://<host>/<database>` URI and
an API key (`--api-key`, or the `INFINO_API_KEY` environment variable). Every
command works exactly as it does locally; only the `--uri` changes. Provision
the database once with `database create`:

```sh
export INFINO_API_KEY=inf_...
infino database create --uri https://<host>/<database>
infino row insert docs --uri https://<host>/<database> --file rows.ndjson --format ndjson
infino bm25-search docs body "object storage" -k 10 --uri https://<host>/<database>
```

Add `--validate` to any command to fail fast at connect on bad credentials or an
unreachable endpoint, rather than on the first query.

### Saving a key with `login`

On a workstation, save the key once instead of exporting it in every shell.
`login` reads the key from a hidden prompt, or from stdin when piped; it never
takes the key as an argument, so it stays out of your shell history, and it
ignores `--api-key` and `INFINO_API_KEY`, so an exported key can't replace the
one you are saving. With a
hosted `--uri` the key is checked against the service before it is saved, and
the URI becomes the profile's default:

```sh
infino login --uri https://<host>/<database>        # prompts for the key
echo "$KEY" | infino login --profile staging --uri https://<host>/<other>
infino table ls                                      # uses the default profile
infino table ls --profile staging                    # or INFINO_PROFILE=staging
infino whoami                                        # profile, key source, uri, masked key
infino logout --profile staging
```

Profiles are stored in `$XDG_CONFIG_HOME/infino/config.toml` (or
`~/.config/infino/config.toml`) on every OS, with mode 0600:

```toml
default_profile = "default"

[profiles.default]
api_key = "inf_..."
uri = "https://<host>/<database>"

[profiles.staging]
api_key = "inf_..."
```

The key in effect comes from, highest first: `--api-key`, `INFINO_API_KEY`, the
profile named by `--profile` / `INFINO_PROFILE`, then `default_profile`. The URI
comes from `--uri` / `INFINO_URI`, then the same profile. In CI and other
automation, keep using `INFINO_API_KEY` from your secret store; `login` is for
interactive machines.

### Server-side loads

On Infino Cloud, `load` asks the service to read files straight from storage
and write them into a table, so the data never passes through your machine.
The source is your own bucket (`--bucket`, with an optional `--prefix`), on the
same cloud as the service, or a prefix in the database's own storage
(`--prefix` alone). Every answer is printed as the service's JSON.

```sh
infino load --uri https://<host>/<database> --bucket exports --prefix tickets/2026/ \
    --table tickets --format ndjson --fts body --fts host:keyword --embed vec:title,body
infino load status tickets --uri https://<host>/<database>
infino load cancel tickets --uri https://<host>/<database>
infino sync tickets --uri https://<host>/<database> --dry-run
```

- `--format`: `parquet` (default), `orc`, `ndjson`, `csv`, `iceberg`, `delta`,
  `elasticsearch_snapshot` or `auto`.
- `--fts COL[:ANALYZER]` (repeatable) picks the full-text indexes; every text
  column is indexed when unset, and `--no-fts` builds none.
- `--embed COL:SRC1,SRC2` builds an embedding column from text columns;
  `--no-embed` builds none.
- `--json-mode promote|paths` sets how a column of JSON documents is stored.
- `--if-exists refuse|append|replace` sets what happens when the table exists.
  On a terminal, `replace` asks before it runs; `--yes` skips the question.
- `--dry-run` runs every check the load is accepted by and writes nothing.
- Without `--table`, one table is loaded per folder under the source, and
  `load` answers with a plan id; follow it with `load plan-status <id>`.

`sync TABLE` brings a table loaded with sync back in line with its source now.
`load` and `sync` refuse a local or object-storage `--uri` before connecting;
to load local files use `table create` or `row insert`.

## Commands

| Command | What it does |
|---|---|
| `table create` | Create a table and load initial rows (`--from-parquet`, or `--schema` + `--file`; indexes via `--fts` / `--fts-option` / `--vector` / `--range` / `--json-paths` or the schema's `index:` section) |
| `row insert` | Append rows from Parquet or NDJSON (files, a directory, a glob, or stdin) |
| `bm25-search` | Ranked keyword (BM25) search |
| `vector-search` | Vector similarity (kNN) search — bring your own query vector |
| `hybrid-search` | Hybrid BM25 + vector search, fused with reciprocal-rank fusion |
| `token-match` / `exact-match` | Unranked token / exact-value match |
| `count` | Count rows matching a keyword query, without fetching them |
| `query` | Run SQL (incl. the `bm25_search()` / `vector_search()` table functions) |
| `table ls` / `table describe` | List tables / show a table's schema |
| `table rm` | Remove a table and reclaim its storage (`--keep-storage` to leave the bytes) |
| `database create` | Provision a hosted database (no-op for local / object-storage backends) |
| `row update` / `row delete` | Change or remove rows matching a `--where` SQL predicate |
| `table optimize` | Compact a table |
| `table gc` | Reclaim orphaned storage objects (maintenance; requires durable storage) |
| `table staleness` | Report whether any full-text index was written by an older engine, and what a reindex would cost (writes nothing) |
| `table reindex` | Repair those indexes (`--mode auto\|rewrite\|reanalyze`; `--plan` lists the superfiles it would repair without rewriting) |
| `load` / `load status` / `load cancel` / `load plan-status` | Infino Cloud only: start a server-side load from a bucket or the database's storage, and follow it |
| `sync` | Infino Cloud only: bring a table loaded with sync back in line with its source |
| `skills install` | Install the bundled agent skills for Claude Code / Cursor |
| `login` / `logout` / `whoami` | Save, remove, or show the API key and default URI for a named profile |

Run `infino <command> --help` for full flags. Output format is `--output
table` (default), `json`, or `csv`.

A string column that holds a JSON document comes out of `--output json` as an
escaped string. Add `--expand-json` to write it as nested JSON instead, at every
depth, so it pipes straight into `jq`:

```bash
infino query "SELECT resource FROM logs LIMIT 1" --output json --expand-json | jq .resource
```

## Confirmations

`table rm`, `table gc`, `row update` and `row delete` ask before they change
anything when run on a terminal, and default to no. Pass `--yes` (or `-y`) to
skip the question. Without a terminal (scripts, agents, CI) nothing is asked and
the command runs as before; `--yes` is still the explicit form to use there.

## Errors and exit codes

| Exit code | Kind | Meaning |
|---|---|---|
| 0 | | Success |
| 1 | `general` | Any other failure |
| 2 | `usage` | Bad arguments or flags |
| 3 | `not_found` | The table or database does not exist |
| 4 | `auth` | The API key or storage credentials were refused (401/403) |
| 5 | `conflict` | The name is already taken, or a concurrent writer won the race |
| 6 | `aborted` | A confirmation was answered no; nothing changed |

With `--output json`, a failure writes exactly one JSON object to stderr and
nothing to stdout:

```json
{"error":{"kind":"not_found","message":"no table `nope` at this location","hint":"run `infino table ls` to see the tables at this location"}}
```

`hint` is present only when there is one. With `table` or `csv` output, errors
stay human-readable text.

## Bulk and multi-file ingest

`--from-parquet` and `row insert --file` accept a single file, a **directory** (all
`*.parquet` inside), a quoted **glob**, or several paths — so a dataset split
across many Parquet files loads directly, no pre-combining needed:

```sh
# a whole directory of parquet parts
infino table create wiki --from-parquet ./wikipedia/data/ --fts body --uri s3://bucket
# or a glob
infino row insert wiki --file './wikipedia/data/*.parquet' --format parquet --uri s3://bucket
```

Ingest is **streamed and committed in windows** (default 256 MiB, set with
`--batch-size-mb`), so peak memory is bounded by the window rather than the
input size — a file far larger than RAM loads fine.

## Vectors

The CLI does **not** embed text — embed your query with your own model, then pass
the vector as a JSON array:

```sh
infino vector-search docs embedding --vector-file query.json -k 10 --uri file://./data
```

## Agent skills

`infino skills install` writes skill files into `~/.claude/skills` so agents
(Claude Code, Cursor) can drive the CLI in natural language:

```sh
infino skills install
infino skills status
```

## License

Apache-2.0. Part of the [infino](https://github.com/infino-ai/infino) project.
