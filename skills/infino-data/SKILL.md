---
name: infino-data
description: Use this skill when the user wants to create an infino table or change its data from the terminal — table create, row insert, row update, row delete, table optimize, table gc. Covers schema definition, indexes, and row loading.
version: 0.1.0
---

# infino data lifecycle

All commands take `--uri` (or `INFINO_URI`).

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

See [references/SCHEMA.md](references/SCHEMA.md) for the YAML schema format and
column types.
