//! Building a table's Arrow schema (from a YAML `--schema` file) and its index
//! spec (from the file's `index:` section and the `--fts` / `--fts-option` /
//! `--vector` / `--range` / `--json-paths` flags).
//!
//! Flags and the YAML `index:` section merge: every column either declares is
//! indexed. A column declared twice for the same index kind, by two flags or
//! by a flag and the YAML, is refused rather than silently overridden.

use std::{collections::HashSet, fs::read_to_string, path::Path, sync::Arc};

use anyhow::{Context, Result, bail};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use clap::Args;
use infino::{FtsField, IndexSpec, JsonPaths, Metric, Stemmer, Stopwords};
use serde::{
    Deserialize, Deserializer,
    de::{DeserializeOwned, Error as _},
};
use serde_yaml::Value;

#[derive(Deserialize)]
struct ColumnSpec {
    name: String,
    #[serde(rename = "type")]
    ty: String,
    #[serde(default)]
    nullable: bool,
}

/// The map form of a `--schema` file. The bare-list form is columns only.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SchemaFile {
    columns: Vec<ColumnSpec>,
    #[serde(default)]
    index: IndexSection,
}

/// Index declarations, from a YAML `index:` section or from the flags.
#[derive(Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexSection {
    #[serde(default, deserialize_with = "name_or_map")]
    fts: Vec<FtsColumn>,
    #[serde(default)]
    vector: Vec<VectorColumn>,
    #[serde(default)]
    range: Vec<String>,
    #[serde(default, deserialize_with = "name_or_map")]
    json_paths: Vec<JsonPathsColumn>,
}

/// One full-text column. Unset options keep the engine's defaults.
#[derive(Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct FtsColumn {
    column: String,
    analyzer: Option<String>,
    stopwords: Option<String>,
    stemmer: Option<String>,
    positions: Option<bool>,
    stored: Option<bool>,
    bm25: Option<Bm25>,
}

impl From<String> for FtsColumn {
    fn from(column: String) -> Self {
        Self {
            column,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Bm25 {
    k1: f32,
    b: f32,
}

#[derive(Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct VectorColumn {
    column: String,
    dim: usize,
    metric: String,
}

#[derive(Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonPathsColumn {
    column: String,
    cap: Option<usize>,
}

impl From<String> for JsonPathsColumn {
    fn from(column: String) -> Self {
        Self { column, cap: None }
    }
}

/// A YAML list whose items are either a bare column name or a full map.
fn name_or_map<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + From<String>,
{
    Vec::<Value>::deserialize(d)?
        .into_iter()
        .map(|v| match v {
            Value::String(s) => Ok(T::from(s)),
            other => serde_yaml::from_value(other).map_err(D::Error::custom),
        })
        .collect()
}

/// The index flags of `table create`.
#[derive(Args, Default)]
pub struct IndexFlags {
    /// Full-text (BM25) index a column (repeatable), optionally naming its
    /// analyzer: `standard` (the default), `keyword`, `pattern`,
    /// `split_by_non_alpha` or `json_path`. The column must be `large_utf8`.
    #[arg(long, value_name = "COL[:ANALYZER]")]
    pub fts: Vec<String>,
    /// Set an option on a column declared with `--fts` (repeatable):
    /// `stopwords=none|english`, `stemmer=none|english`,
    /// `positions=true|false`, `stored=true|false` or `bm25=K1,B`.
    #[arg(long, value_name = "COL:KEY=VALUE")]
    pub fts_option: Vec<String>,
    /// Mark a column as vector indexed (repeatable). IVF centroid count
    /// is derived from the data at build time, not declared here.
    #[arg(long, value_name = "COL:DIM:METRIC")]
    pub vector: Vec<String>,
    /// Range index an integer, float, date or timestamp column (repeatable).
    #[arg(long, value_name = "COL")]
    pub range: Vec<String>,
    /// Store a JSON text column's paths as typed columns (repeatable), at
    /// most CAP paths per superfile (default 1024, at most 16384).
    #[arg(long, value_name = "COL[:CAP]")]
    pub json_paths: Vec<String>,
}

impl IndexFlags {
    fn to_section(&self) -> Result<IndexSection> {
        let mut fts: Vec<FtsColumn> = self
            .fts
            .iter()
            .map(|entry| match entry.split_once(':') {
                Some((column, analyzer)) => FtsColumn {
                    analyzer: Some(analyzer.to_string()),
                    ..FtsColumn::from(column.to_string())
                },
                None => FtsColumn::from(entry.clone()),
            })
            .collect();
        for entry in &self.fts_option {
            let (column, key, value) = entry
                .split_once(':')
                .and_then(|(c, kv)| kv.split_once('=').map(|(k, v)| (c, k, v)))
                .with_context(|| {
                    format!("--fts-option must be `column:key=value`, got {entry:?}")
                })?;
            let Some(field) = fts.iter_mut().find(|f| f.column == column) else {
                bail!("--fts-option {entry:?}: no --fts flag declares column `{column}`");
            };
            match key {
                "stopwords" => field.stopwords = Some(value.to_string()),
                "stemmer" => field.stemmer = Some(value.to_string()),
                "positions" => field.positions = Some(parse_bool(entry, value)?),
                "stored" => field.stored = Some(parse_bool(entry, value)?),
                "bm25" => {
                    let (k1, b) = value
                        .split_once(',')
                        .and_then(|(k1, b)| Some((k1.trim().parse().ok()?, b.trim().parse().ok()?)))
                        .with_context(|| {
                            format!(
                                "--fts-option {entry:?}: bm25 must be `K1,B`, e.g. `bm25=1.2,0.75`"
                            )
                        })?;
                    field.bm25 = Some(Bm25 { k1, b });
                }
                other => bail!(
                    "--fts-option {entry:?}: unknown option `{other}`; use stopwords, stemmer, positions, stored or bm25"
                ),
            }
        }
        let vector = self
            .vector
            .iter()
            .map(|e| parse_vector(e))
            .collect::<Result<_>>()?;
        let json_paths = self
            .json_paths
            .iter()
            .map(|entry| {
                Ok(match entry.split_once(':') {
                    Some((column, cap)) => JsonPathsColumn {
                        column: column.to_string(),
                        cap: Some(cap.parse().with_context(|| {
                            format!("--json-paths cap in {entry:?} must be a whole number")
                        })?),
                    },
                    None => JsonPathsColumn::from(entry.clone()),
                })
            })
            .collect::<Result<_>>()?;
        Ok(IndexSection {
            fts,
            vector,
            range: self.range.clone(),
            json_paths,
        })
    }
}

fn parse_bool(entry: &str, value: &str) -> Result<bool> {
    value
        .parse()
        .with_context(|| format!("--fts-option {entry:?}: expected true or false"))
}

/// Parse a `--schema` file: a list of `{name, type, nullable?}` columns, or a
/// map with that list under `columns:` and an optional `index:` section.
pub fn schema_from_yaml(path: &Path) -> Result<(SchemaRef, IndexSection)> {
    let text =
        read_to_string(path).with_context(|| format!("reading schema {}", path.display()))?;
    parse_schema(&text)
}

fn parse_schema(text: &str) -> Result<(SchemaRef, IndexSection)> {
    let value: Value = serde_yaml::from_str(text).context("parsing schema YAML")?;
    let (columns, index) = if value.is_sequence() {
        let columns: Vec<ColumnSpec> = serde_yaml::from_str(text).context("parsing schema YAML")?;
        (columns, IndexSection::default())
    } else {
        let file: SchemaFile = serde_yaml::from_str(text).context(
            "parsing schema YAML (a list of columns, or a map with `columns:` and `index:`)",
        )?;
        (file.columns, file.index)
    };
    let fields = columns
        .iter()
        .map(|c| Ok(Field::new(&c.name, parse_type(&c.ty)?, c.nullable)))
        .collect::<Result<Vec<_>>>()?;
    Ok((Arc::new(Schema::new(fields)), index))
}

/// Build the `IndexSpec` from the flags merged with a YAML `index:` section.
pub fn index_spec(flags: &IndexFlags, yaml: IndexSection) -> Result<IndexSpec> {
    let mut all = flags.to_section()?;
    all.fts.extend(yaml.fts);
    all.vector.extend(yaml.vector);
    all.range.extend(yaml.range);
    all.json_paths.extend(yaml.json_paths);

    once("fts", all.fts.iter().map(|f| &f.column))?;
    once("vector", all.vector.iter().map(|v| &v.column))?;
    once("range", all.range.iter())?;
    once("json_paths", all.json_paths.iter().map(|j| &j.column))?;

    let mut spec = IndexSpec::new();
    for f in all.fts {
        spec = spec.fts(fts_field(f)?);
    }
    for v in all.vector {
        spec = spec.vector(v.column, v.dim, metric_from_str(&v.metric)?);
    }
    for column in all.range {
        spec = spec.range(column);
    }
    for j in all.json_paths {
        let mut paths = JsonPaths::new(j.column);
        if let Some(cap) = j.cap {
            paths = paths.cap(cap);
        }
        spec = spec.json_paths(paths);
    }
    Ok(spec)
}

/// Refuse a column declared twice for one index kind.
fn once<'a>(kind: &str, columns: impl Iterator<Item = &'a String>) -> Result<()> {
    let mut seen = HashSet::new();
    for column in columns {
        if !seen.insert(column) {
            bail!(
                "column `{column}` is declared twice for the {kind} index; declare it once, \
                 either as a flag or in the --schema `index:` section"
            );
        }
    }
    Ok(())
}

/// Turn one declared column into the engine's `FtsField`. The analyzer name
/// is checked by the engine at `create_table`, which lists the valid ones.
fn fts_field(f: FtsColumn) -> Result<FtsField> {
    let column = f.column;
    let mut field = FtsField::new(column.as_str());
    if let Some(analyzer) = f.analyzer {
        field = field.analyzer(analyzer);
    }
    if let Some(name) = f.stopwords {
        field = field.stopwords(match name.as_str() {
            "none" => Stopwords::None,
            other => Stopwords::from_name(other).with_context(|| {
                format!("FTS column `{column}`: unknown stopwords {other:?}; use none or english")
            })?,
        });
    }
    if let Some(name) = f.stemmer {
        field = field.stemmer(match name.as_str() {
            "none" => Stemmer::None,
            other => Stemmer::from_name(other).with_context(|| {
                format!("FTS column `{column}`: unknown stemmer {other:?}; use none or english")
            })?,
        });
    }
    if let Some(positions) = f.positions {
        field = field.positions(positions);
    }
    if let Some(stored) = f.stored {
        field = field.stored(stored);
    }
    if let Some(Bm25 { k1, b }) = f.bm25 {
        field = field.bm25(k1, b);
    }
    Ok(field)
}

/// Parse `column:dim:metric`, e.g. `embedding:384:cosine`. The IVF centroid
/// count is derived from the data at build time, not declared here.
fn parse_vector(entry: &str) -> Result<VectorColumn> {
    let parts: Vec<&str> = entry.split(':').collect();
    if parts.len() != 3 {
        bail!("--vector must be `column:dim:metric`, got {entry:?}");
    }
    let dim = parts[1]
        .parse()
        .with_context(|| format!("vector dim in {entry:?}"))?;
    metric_from_str(parts[2])?;
    Ok(VectorColumn {
        column: parts[0].to_string(),
        dim,
        metric: parts[2].to_string(),
    })
}

fn metric_from_str(s: &str) -> Result<Metric> {
    match s.to_ascii_lowercase().as_str() {
        "cosine" => Ok(Metric::Cosine),
        "l2sq" | "l2" => Ok(Metric::L2Sq),
        "negdot" | "dot" => Ok(Metric::NegDot),
        other => bail!("unknown metric {other:?}; use cosine, l2sq, or negdot"),
    }
}

/// Map a type string to an Arrow `DataType`.
fn parse_type(ty: &str) -> Result<DataType> {
    Ok(match ty.trim().to_ascii_lowercase().as_str() {
        "int8" => DataType::Int8,
        "int16" => DataType::Int16,
        "int32" => DataType::Int32,
        "int64" | "int" => DataType::Int64,
        "uint8" => DataType::UInt8,
        "uint16" => DataType::UInt16,
        "uint32" => DataType::UInt32,
        "uint64" => DataType::UInt64,
        "float32" | "float" => DataType::Float32,
        "float64" | "double" => DataType::Float64,
        "utf8" | "string" | "str" => DataType::Utf8,
        // infino's full-text index requires LargeUtf8, so FTS columns use this.
        "large_utf8" | "largeutf8" | "large_string" | "largestring" => DataType::LargeUtf8,
        "bool" | "boolean" => DataType::Boolean,
        "date32" => DataType::Date32,
        other => parse_fixed_size_list(other)
            .with_context(|| format!("unsupported column type {ty:?}"))?,
    })
}

/// Parse `fixed_size_list<float32,384>` — the vector column type.
fn parse_fixed_size_list(ty: &str) -> Result<DataType> {
    let inner = ty
        .strip_prefix("fixed_size_list<")
        .and_then(|s| s.strip_suffix('>'))
        .context("not a fixed_size_list")?;
    let (item, len) = inner
        .split_once(',')
        .context("fixed_size_list needs <type,len>")?;
    let item_type = parse_type(item)?;
    let len: i32 = len.trim().parse().context("fixed_size_list length")?;
    Ok(DataType::FixedSizeList(
        Arc::new(Field::new("item", item_type, false)),
        len,
    ))
}

#[cfg(test)]
mod tests {
    use arrow::{
        array::{Int64Array, LargeStringArray, RecordBatch},
        util::pretty::pretty_format_batches,
    };
    use infino::{Connection, connect};

    use super::*;

    fn flags(fts: &[&str], fts_option: &[&str], json_paths: &[&str]) -> IndexFlags {
        let owned = |v: &[&str]| v.iter().map(|s| s.to_string()).collect();
        IndexFlags {
            fts: owned(fts),
            fts_option: owned(fts_option),
            json_paths: owned(json_paths),
            ..IndexFlags::default()
        }
    }

    fn err(result: Result<impl std::fmt::Debug>) -> String {
        format!("{:#}", result.expect_err("expected an error"))
    }

    #[test]
    fn fts_flags_take_an_optional_analyzer_and_options() {
        let section = flags(
            &["body", "doc:json_path"],
            &[
                "body:stopwords=english",
                "body:stemmer=english",
                "body:positions=true",
                "body:stored=false",
                "body:bm25=1.5,0.5",
            ],
            &["doc", "meta:64"],
        )
        .to_section()
        .expect("parse");
        assert_eq!(
            section.fts,
            vec![
                FtsColumn {
                    column: "body".into(),
                    stopwords: Some("english".into()),
                    stemmer: Some("english".into()),
                    positions: Some(true),
                    stored: Some(false),
                    bm25: Some(Bm25 { k1: 1.5, b: 0.5 }),
                    ..FtsColumn::default()
                },
                FtsColumn {
                    column: "doc".into(),
                    analyzer: Some("json_path".into()),
                    ..FtsColumn::default()
                },
            ]
        );
        assert_eq!(
            section.json_paths,
            vec![
                JsonPathsColumn::from("doc".to_string()),
                JsonPathsColumn {
                    column: "meta".into(),
                    cap: Some(64)
                },
            ]
        );
    }

    #[test]
    fn bad_fts_options_are_refused_by_name() {
        for (option, expect) in [
            (
                "ghost:stemmer=english",
                "no --fts flag declares column `ghost`",
            ),
            ("body:color=red", "unknown option `color`"),
            ("body:positions=yes", "expected true or false"),
            ("body:bm25=1.2", "bm25 must be `K1,B`"),
            ("body", "must be `column:key=value`"),
        ] {
            let message = err(flags(&["body"], &[option], &[]).to_section());
            assert!(message.contains(expect), "{option}: {message}");
        }
        let message = err(index_spec(
            &flags(&["body"], &["body:stemmer=porter"], &[]),
            IndexSection::default(),
        ));
        assert!(message.contains("unknown stemmer \"porter\""), "{message}");
        let message = err(flags(&[], &[], &["doc:many"]).to_section());
        assert!(message.contains("must be a whole number"), "{message}");
    }

    #[test]
    fn a_bare_column_list_still_parses() {
        let (schema, index) =
            parse_schema("- {name: id, type: int64}\n- {name: body, type: large_utf8}\n")
                .expect("parse");
        assert_eq!(schema.fields().len(), 2);
        assert_eq!(index, IndexSection::default());
    }

    #[test]
    fn the_index_section_parses_every_kind() {
        let (schema, index) = parse_schema(
            r#"
columns:
  - {name: body, type: large_utf8}
  - {name: doc, type: large_utf8}
  - {name: price, type: float64}
  - {name: embedding, type: "fixed_size_list<float32,4>"}
index:
  fts:
    - body
    - {column: doc, analyzer: json_path, positions: true, bm25: {k1: 1.0, b: 0.5}}
  vector:
    - {column: embedding, dim: 4, metric: cosine}
  range: [price]
  json_paths:
    - {column: doc, cap: 128}
"#,
        )
        .expect("parse");
        assert_eq!(schema.fields().len(), 4);
        assert_eq!(index.fts[0], FtsColumn::from("body".to_string()));
        assert_eq!(index.fts[1].analyzer.as_deref(), Some("json_path"));
        assert_eq!(index.fts[1].positions, Some(true));
        assert_eq!(index.fts[1].bm25, Some(Bm25 { k1: 1.0, b: 0.5 }));
        assert_eq!(index.vector[0].dim, 4);
        assert_eq!(index.range, vec!["price".to_string()]);
        assert_eq!(index.json_paths[0].cap, Some(128));
        index_spec(&IndexFlags::default(), index).expect("build");
    }

    #[test]
    fn a_typo_in_the_index_section_is_named() {
        let message = err(parse_schema(
            "columns: [{name: body, type: large_utf8}]\nindex:\n  fts:\n    - {column: body, analyser: keyword}\n",
        ));
        assert!(message.contains("analyser"), "{message}");
    }

    #[test]
    fn flags_and_yaml_merge_but_a_column_declared_in_both_is_refused() {
        let yaml = || {
            parse_schema("columns: [{name: body, type: large_utf8}]\nindex: {fts: [body]}\n")
                .expect("parse")
                .1
        };
        index_spec(&flags(&["title"], &[], &[]), yaml()).expect("merge");
        let message = err(index_spec(&flags(&["body:keyword"], &[], &[]), yaml()));
        assert!(
            message.contains("column `body` is declared twice for the fts index"),
            "{message}"
        );
    }

    const DOCS: &str = "columns:\n  - {name: id, type: int64}\n  - {name: host, type: large_utf8}\n  - {name: doc, type: large_utf8}\n";

    fn rows(schema: SchemaRef) -> RecordBatch {
        RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int64Array::from(vec![1, 2, 3])),
                Arc::new(LargeStringArray::from(vec![
                    "api.example.com",
                    "API.example.com",
                    "db.example.com",
                ])),
                Arc::new(LargeStringArray::from(vec![
                    r#"{"a":1,"answer":{"comment":"fast and good"},"note":"slow"}"#,
                    r#"{"a":2,"answer":{"comment":"slow to load"}}"#,
                    r#"{"a":3,"answer":{"comment":"slow but fine"}}"#,
                ])),
            ],
        )
        .expect("batch")
    }

    fn create(conn: &Connection, yaml: &str, index_flags: &IndexFlags) -> Result<()> {
        let (schema, index) = parse_schema(yaml)?;
        let spec = index_spec(index_flags, index)?;
        let table = conn.create_table("t", schema.clone(), spec)?;
        table.append(&rows(schema), None)?;
        Ok(())
    }

    fn sql(conn: &Connection, query: &str) -> String {
        let batches = conn.query_sql(query).expect(query);
        pretty_format_batches(&batches).expect("format").to_string()
    }

    #[test]
    fn json_path_analyzer_and_typed_paths_from_yaml_answer_end_to_end() {
        let conn = connect("memory://").expect("connect");
        let yaml = DOCS.to_string()
            + "index:\n  fts:\n    - {column: doc, analyzer: json_path}\n  json_paths: [doc]\n";
        create(&conn, &yaml, &IndexFlags::default()).expect("create");

        let ranged = sql(
            &conn,
            "SELECT id FROM t WHERE json_get_int(doc, 'a') > 1 ORDER BY id",
        );
        assert!(
            ranged.contains("| 2 ") && ranged.contains("| 3 ") && !ranged.contains("| 1 "),
            "{ranged}"
        );

        // Row 1 says "slow" only outside `answer.comment`, so a field search
        // must not return it.
        let fielded = sql(
            &conn,
            "SELECT id FROM bm25_search('t', 'doc.answer.comment', 'slow', 5) ORDER BY id",
        );
        assert!(
            fielded.contains("| 2 ") && fielded.contains("| 3 ") && !fielded.contains("| 1 "),
            "{fielded}"
        );
    }

    #[test]
    fn keyword_analyzer_from_flags_matches_whole_values() {
        let conn = connect("memory://").expect("connect");
        create(&conn, DOCS, &flags(&["host:keyword"], &[], &[])).expect("create");
        let table = conn.open_table("t").expect("open");
        let hits = table
            .exact_match("host", "api.example.com", None)
            .expect("exact_match");
        let found: usize = hits.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(found, 1, "keyword keeps case, so API.example.com differs");
    }

    #[test]
    fn a_bad_analyzer_and_a_zero_cap_are_refused_clearly() {
        let conn = connect("memory://").expect("connect");
        let message = err(create(&conn, DOCS, &flags(&["doc:jsonpath"], &[], &[])));
        assert!(
            message.contains("unsupported analyzer \"jsonpath\"") && message.contains("json_path"),
            "{message}"
        );

        let message = err(create(&conn, DOCS, &flags(&[], &[], &["doc:0"])));
        assert!(
            message.contains("the cap must be from 1 to 16384, not 0"),
            "{message}"
        );
    }
}
