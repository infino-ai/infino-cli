---
name: infino-data
description: Use this skill when the user wants to create an infino table or change its data from the terminal — table create, row insert, row update, row delete, table optimize, table gc, table staleness, table reindex, load, sync. Covers schema definition, indexes, and row loading.
version: 0.1.0
---

# infino data lifecycle

All commands take `--uri` (or `INFINO_URI`).

## Running unattended

- Pass `--output json`. A failure then prints one JSON object to stderr,
  `{"error": {"kind": "...", "message": "...", "hint": "..."}}`, and leaves
  stdout empty.
- Check the exit code: `0` ok, `1` general, `2` usage, `3` not found,
  `4` auth (key or credentials refused), `5` conflict (name taken or a
  concurrent writer; retry), `6` aborted at a confirmation.
- Pass `--yes` on `table rm`, `table gc`, `row update`, `row delete` and
  `load --if-exists replace`.
  On a terminal they ask before changing anything; `--yes` skips that.

## Authenticating to the hosted service

- In CI or any non-interactive run, set `INFINO_API_KEY` from the secret store.
- On a workstation, the user may have run `infino login` (key saved to
  `~/.config/infino/config.toml`). Then `--uri` can be omitted if the profile
  has one; `--profile <name>` (or `INFINO_PROFILE`) picks another profile.
- Run `infino whoami --output json` to see which profile, key source
  (`flag`, `env` or `profile`) and URI are in effect. It prints a masked key.
- Never pass the key on the command line yourself, and never print it. To
  save one, pipe it: `printf %s "$KEY" | infino login --uri <uri>`.
- Precedence: `--api-key`, then `INFINO_API_KEY`, then the selected profile,
  then the default profile. `login` itself reads the key only from the prompt
  or stdin, never from `--api-key` or `INFINO_API_KEY`.

## Create a table (and seed it)

A table is durable only after its first commit, so `table create` loads initial
rows too:

```
# Schema + data from one Parquet file:
infino table create docs <uri> --from-parquet seed.parquet --fts body

# Or a YAML schema plus a data file:
infino table create docs --uri <uri> --schema schema.yaml --file seed.ndjson \
    --fts body --vector embedding:384:cosine
```

- `--fts <col>[:analyzer]`: full-text (BM25) index (the column must be
  `large_utf8`). Analyzers: `standard` (default), `keyword` (whole value,
  exact case, for `exact-match`), `pattern`, `split_by_non_alpha` (logs) and
  `json_path` (a column of JSON documents).
- `--fts-option <col>:<key>=<value>`: an option on an `--fts` column, one per
  flag: `stopwords=none|english`, `stemmer=none|english`, `positions=true`
  (needed for phrase queries), `stored=false` (index-only), `bm25=K1,B`.
- `--vector <col:dim:metric>`: vector index; metric is `cosine`,
  `l2sq`, or `negdot`. IVF centroid count is derived from the data at build
  time, not declared here.
- `--range <col>`: range index on an integer, float, date or timestamp column.
- `--json-paths <col>[:cap]`: store a JSON column's paths as typed columns
  (default cap 1024), so `json_get_int(doc, 'a') > 1` reads typed values.

The same indexes can live in the YAML schema's `index:` section (see
[references/SCHEMA.md](references/SCHEMA.md)). Flags add to it; a column
declared in both for the same index is an error.

```
# JSON documents: path search plus typed paths
infino table create events --uri <uri> --schema schema.yaml --file seed.ndjson \
    --fts doc:json_path --json-paths doc --fts host:keyword
```

## Load more rows

```
infino row insert docs --uri <uri> --file data.parquet                 # parquet
cat rows.ndjson | infino row insert docs --uri <uri> --format ndjson   # ndjson via stdin
```

## Change rows

```
infino row update docs --where "id = 42" --set-file new.ndjson --uri <uri>
infino row delete docs --where "ts < '2026-01-01'" --uri <uri>
```

`--where` is a SQL predicate resolved against the table schema. `update` replaces
matched rows with the values in `--set-file` (Parquet or NDJSON).

## Compact

```
infino table optimize docs --uri <uri> [--max-merge-input-mb N] [--min-fill-percent P] \
    [--target-superfile-size-mb S]
```

## Reclaim storage (gc)

Delete orphaned objects left by compaction or interrupted writes. Requires
durable storage. `--older-than-secs` is a safety window (default `0`) so a
concurrent reader or writer is never raced.

```
infino table gc docs --uri <uri> [--older-than-secs N]
```

## Reindex after an engine upgrade

A table keeps working after an upgrade, but superfiles an older engine wrote
can carry an older index layout or terms from an older text analysis. Nothing
migrates them automatically. Check first; it writes nothing:

```
infino table staleness docs --uri <uri>
```

`current` is `true` when a reindex would do nothing. Otherwise
`needing_rewrite` and `awaiting_reanalysis` count the superfiles behind, and
`bytes_to_rewrite` sizes the cheap repair. `unrepairable_columns` names
index-only columns (`stored=false`) that only a re-ingest can fix.

```
infino table reindex docs --uri <uri> --plan                 # list what would be repaired
infino table reindex docs --uri <uri>                        # repair (--mode auto)
infino table reindex docs --uri <uri> --mode rewrite         # layout only, cheap
```

`--mode auto` (default) gives each superfile the cheapest repair that makes it
current; `rewrite` fixes layout only; `reanalyze` re-tokenizes stored text and
is expensive. A reindex is idempotent: run it again if `held_by_another_run` is
non-zero. Both commands need durable storage and print rows, so `--output json`
works.

## Server-side loads (Infino Cloud only)

For large data already in a bucket, have the service load it instead of
streaming it through `row insert`. Needs an `https://<host>/<database>` URI;
local and object-storage URIs are refused.

```
infino load --uri <uri> --bucket exports --prefix tickets/ --table tickets \
    --format ndjson --fts body --embed vec:title,body --dry-run   # check first
infino load --uri <uri> --bucket exports --prefix tickets/ --table tickets --format ndjson
infino load status tickets --uri <uri>        # poll until the load has ended
infino load cancel tickets --uri <uri>        # stop it, or clear an ended record
infino sync tickets --uri <uri> [--dry-run]   # re-sync a table loaded with sync
```

- `--prefix` alone reads from the database's own storage.
- Without `--table`, one table per folder is loaded and the answer carries a
  plan id: follow it with `infino load plan-status <id>`.
- Pass `--if-exists refuse` unless the user asks otherwise. Use `append` to add
  to a table; use `replace` only when the user explicitly asks to replace the
  table.
- Output is always the service's JSON.

See [references/SCHEMA.md](references/SCHEMA.md) for the YAML schema format and
column types.
