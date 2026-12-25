# infino schema & indexes — reference

## YAML schema (`--schema`)

A list of column definitions. Each has `name`, `type`, and optional `nullable`
(default false):

```yaml
- {name: id, type: int64}
- {name: body, type: large_utf8}
- {name: lang, type: utf8, nullable: true}
- {name: embedding, type: "fixed_size_list<float32,384>"}
```

Pair `--schema` with `--file <data>` so the table is seeded (and durable) on
creation.

### Supported types

- Integers: `int8` `int16` `int32` `int64` (`int`); `uint8` `uint16` `uint32` `uint64`
- Floats: `float32` (`float`), `float64` (`double`)
- Text: `utf8` (`string`), **`large_utf8`** — full-text (`--fts`) columns must be
  `large_utf8`
- `bool` (`boolean`), `date32`
- Vectors: `fixed_size_list<float32,N>` where `N` is the dimension

## Inferring the schema from Parquet (`--from-parquet`)

`--from-parquet seed.parquet` takes the schema from the file's Arrow schema **and**
loads that file as the initial rows — no YAML needed. Parquet `string` columns
become `large_utf8`, so any of them can take `--fts`. `row insert --file` casts
a Parquet file's string columns to the table's string type the same way.

## Indexes

Indexes are declared with flags (they work with either schema source), in the
YAML schema's `index:` section, or both. Flags add to the YAML; a column
declared twice for the same index (by two flags, or a flag and the YAML) is an
error.

### Flags

- `--fts <column>[:analyzer]`: BM25 full-text index (repeatable). Column must
  be `large_utf8`. Analyzer is `standard` (default), `keyword`, `pattern`,
  `split_by_non_alpha` or `json_path`.
- `--fts-option <column>:<key>=<value>`: an option on an `--fts` column
  (repeatable): `stopwords=none|english`, `stemmer=none|english`,
  `positions=true|false`, `stored=true|false`, `bm25=K1,B`.
- `--vector <column:dim:metric>`: IVF vector index (repeatable).
  - `dim`: vector dimension (match the column's `fixed_size_list` length).
  - `metric`: `cosine`, `l2sq` (`l2`), or `negdot` (`dot`).
  - IVF centroid count is derived from the data at build time, not declared here.
- `--range <column>`: range index on an integer, float, date or timestamp
  column (repeatable).
- `--json-paths <column>[:cap]`: store a JSON text column's paths as typed
  columns, at most `cap` per superfile (default 1024, 1 to 16384).

Example: `--fts body --fts-option body:stemmer=english --vector embedding:384:cosine`.

### YAML `index:` section

Write the schema as a map: the column list under `columns:`, the indexes under
`index:`. An `fts` or `json_paths` entry is a bare column name or a map.

```yaml
columns:
  - {name: id, type: int64}
  - {name: body, type: large_utf8}
  - {name: host, type: large_utf8}
  - {name: doc, type: large_utf8}
  - {name: price, type: float64}
  - {name: embedding, type: "fixed_size_list<float32,384>"}
index:
  fts:
    - column: body
      stopwords: english
      stemmer: english
      positions: true
      bm25: {k1: 1.2, b: 0.75}
    - {column: host, analyzer: keyword}
    - {column: doc, analyzer: json_path}
  vector:
    - {column: embedding, dim: 384, metric: cosine}
  range: [price]
  json_paths:
    - {column: doc, cap: 1024}
```

With `doc` indexed this way, `json_get_int(doc, 'a') > 1` reads typed values
and `bm25_search('t', 'doc.answer.comment', 'slow', 5)` searches one field.
