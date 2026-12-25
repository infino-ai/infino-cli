//! End-to-end checks of what an agent driving the CLI relies on: exit codes,
//! the JSON error shape, a clean stdout on failure, and destructive commands
//! still running unattended when there is no terminal.

use std::{
    io::{Read, Write},
    net::TcpListener,
    path::PathBuf,
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
};

use serde_json::Value;

/// A fresh, empty `file://` location for one test.
fn location(tag: &str) -> (PathBuf, String) {
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "infino-cli-agent-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let uri = format!("file://{}", dir.join("data").display());
    (dir, uri)
}

/// Run the binary with no terminal attached: stdin is fed `input` (or closed).
fn infino(args: &[&str], input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_infino"))
        .args(args)
        .arg("--no-disk-cache")
        .env_remove("INFINO_URI")
        .env_remove("INFINO_API_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

/// A location holding table `docs` with ids 1, 2 and 3.
fn seeded(tag: &str) -> (PathBuf, String) {
    let (dir, uri) = location(tag);
    let schema = dir.join("schema.yaml");
    std::fs::write(
        &schema,
        "- {name: id, type: int64}\n- {name: body, type: large_utf8}\n",
    )
    .unwrap();
    let out = infino(
        &[
            "table",
            "create",
            "docs",
            "--uri",
            &uri,
            "--schema",
            schema.to_str().unwrap(),
        ],
        "{\"id\":1,\"body\":\"a\"}\n{\"id\":2,\"body\":\"b\"}\n{\"id\":3,\"body\":\"c\"}\n",
    );
    assert!(out.status.success(), "seed: {out:?}");
    (dir, uri)
}

fn json_error(out: &Output) -> Value {
    let stderr = String::from_utf8_lossy(&out.stderr);
    let line = stderr
        .lines()
        .last()
        .unwrap_or_else(|| panic!("no stderr: {out:?}"));
    let v: Value = serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {stderr}"));
    assert!(v["error"]["message"].is_string(), "{v}");
    v
}

#[test]
fn missing_table_is_not_found_with_a_json_error_and_clean_stdout() {
    let (_dir, uri) = seeded("notfound");
    for args in [
        vec!["table", "rm", "nope", "--output", "json"],
        vec!["table", "describe", "nope", "--output", "json"],
    ] {
        let mut args = args;
        args.extend(["--uri", &uri]);
        let out = infino(&args, "");
        assert_eq!(out.status.code(), Some(3), "{args:?}: {out:?}");
        assert!(out.stdout.is_empty(), "stdout must stay clean: {out:?}");
        let v = json_error(&out);
        assert_eq!(v["error"]["kind"], "not_found", "{v}");
        assert!(v["error"]["hint"].is_string());
    }
}

#[test]
fn general_failure_is_exit_one_with_json() {
    let (_dir, uri) = seeded("general");
    let out = infino(
        &[
            "query",
            "SELEKT nonsense",
            "--output",
            "json",
            "--uri",
            &uri,
        ],
        "",
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
    assert_eq!(json_error(&out)["error"]["kind"], "general");
}

#[test]
fn creating_an_existing_table_is_a_conflict() {
    let (dir, uri) = seeded("conflict");
    let out = infino(
        &[
            "table",
            "create",
            "docs",
            "--uri",
            &uri,
            "--output",
            "json",
            "--schema",
            dir.join("schema.yaml").to_str().unwrap(),
        ],
        "{\"id\":9,\"body\":\"z\"}\n",
    );
    assert_eq!(out.status.code(), Some(5), "{out:?}");
    assert_eq!(json_error(&out)["error"]["kind"], "conflict");
}

#[test]
fn text_output_keeps_the_human_error() {
    let (_dir, uri) = seeded("text");
    let out = infino(&["table", "rm", "nope", "--uri", &uri], "");
    assert_eq!(out.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.starts_with("Error: no table `nope`"),
        "human text, not JSON: {stderr}"
    );
}

#[test]
fn usage_errors_are_exit_two_and_json_when_asked() {
    let out = infino(&["table", "frobnicate", "--output", "json"], "");
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(out.stdout.is_empty());
    assert_eq!(json_error(&out)["error"]["kind"], "usage");

    // Without json, clap's own message and exit code are untouched.
    let out = infino(&["table", "frobnicate"], "");
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("error:"));
}

#[test]
fn json_usage_error_names_the_missing_argument() {
    let out = infino(&["table", "describe", "--output", "json"], "");
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert_eq!(
        json_error(&out)["error"]["message"],
        "the following required arguments were not provided: <TABLE>"
    );
}

/// Write `(id, body)` rows to a Parquet file with `body` as plain `string`
/// (Arrow `Utf8`), the type most Parquet writers produce.
fn write_utf8_parquet(path: &std::path::Path, rows: &[(i64, &str)]) {
    use std::sync::Arc;

    use arrow::{
        array::{Int64Array, RecordBatch, StringArray},
        datatypes::{DataType, Field, Schema},
    };
    use parquet::arrow::ArrowWriter;

    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("body", DataType::Utf8, false),
    ]));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(Int64Array::from_iter_values(rows.iter().map(|r| r.0))),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.1))),
        ],
    )
    .unwrap();
    let mut writer =
        ArrowWriter::try_new(std::fs::File::create(path).unwrap(), schema, None).unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();
}

#[test]
fn string_parquet_columns_are_full_text_searchable() {
    let (dir, uri) = location("utf8-parquet");
    let first = dir.join("first.parquet");
    write_utf8_parquet(&first, &[(1, "the quick brown fox"), (2, "a lazy dog")]);
    let out = infino(
        &[
            "table",
            "create",
            "docs",
            "--uri",
            &uri,
            "--from-parquet",
            first.to_str().unwrap(),
            "--fts",
            "body",
        ],
        "",
    );
    assert!(out.status.success(), "create: {out:?}");

    let ids = |term: &str| {
        let out = infino(
            &[
                "bm25-search",
                "docs",
                "body",
                term,
                "--fields",
                "id",
                "--output",
                "json",
                "--uri",
                &uri,
            ],
            "",
        );
        assert!(out.status.success(), "search {term}: {out:?}");
        let text = String::from_utf8_lossy(&out.stdout);
        let rows: Vec<Value> = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .flat_map(|l| match serde_json::from_str::<Value>(l).unwrap() {
                Value::Array(rows) => rows,
                row => vec![row],
            })
            .collect();
        rows.iter()
            .map(|r| r["id"].as_i64().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids("fox"), [1]);

    // A second `string` file appends to the now `large_utf8` table.
    let second = dir.join("second.parquet");
    write_utf8_parquet(&second, &[(3, "another fox appears")]);
    let out = infino(
        &[
            "row",
            "insert",
            "docs",
            "--file",
            second.to_str().unwrap(),
            "--uri",
            &uri,
        ],
        "",
    );
    assert!(out.status.success(), "insert: {out:?}");
    let mut found = ids("fox");
    found.sort();
    assert_eq!(found, [1, 3]);
    assert_eq!(ids("appears"), [3]);
}

#[test]
fn destructive_commands_run_unattended_without_a_terminal() {
    let (dir, uri) = seeded("unattended");
    let count = |uri: &str| {
        let out = infino(
            &[
                "query",
                "SELECT count(*) AS n FROM docs",
                "--output",
                "json",
                "--uri",
                uri,
            ],
            "",
        );
        assert!(out.status.success(), "{out:?}");
        let row: Value = serde_json::from_slice(&out.stdout).unwrap();
        row["n"].as_i64().unwrap()
    };

    // No --yes and no terminal: proceeds as it did before confirmations.
    // stdin even says "n", which must not be read.
    let out = infino(
        &["row", "delete", "docs", "--where", "id = 1", "--uri", &uri],
        "n\n",
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(count(&uri), 2);

    let set = dir.join("set.ndjson");
    std::fs::write(&set, "{\"id\":2,\"body\":\"bb\"}\n").unwrap();
    let out = infino(
        &[
            "row",
            "update",
            "docs",
            "--where",
            "id = 2",
            "--set-file",
            set.to_str().unwrap(),
            "--uri",
            &uri,
        ],
        "",
    );
    assert!(out.status.success(), "{out:?}");

    let out = infino(&["table", "gc", "docs", "--uri", &uri, "-y"], "");
    assert!(out.status.success(), "{out:?}");

    let out = infino(&["table", "rm", "docs", "--uri", &uri, "--yes"], "");
    assert!(out.status.success(), "{out:?}");
    let out = infino(&["table", "ls", "--uri", &uri], "");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "(no tables)");
}

#[test]
fn a_refused_key_on_a_hosted_target_is_an_auth_error() {
    // A stand-in service that refuses every request with 401.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            // Read the whole request (headers and body) before answering:
            // closing with unread bytes resets the connection, and the client
            // then sees a transport error instead of the 401.
            let mut req = Vec::new();
            let mut buf = [0u8; 8192];
            loop {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
                let text = String::from_utf8_lossy(&req);
                if let Some(end) = text.find("\r\n\r\n") {
                    let len = text[..end]
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    if req.len() >= end + 4 + len {
                        break;
                    }
                }
            }
            let body = "bad key";
            let _ = write!(
                stream,
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    let uri = format!("http://127.0.0.1:{port}/db");
    let out = infino(
        &[
            "table",
            "ls",
            "--uri",
            &uri,
            "--api-key",
            "FAKE-refused-key",
            "--output",
            "json",
        ],
        "",
    );
    assert_eq!(out.status.code(), Some(4), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
    assert_eq!(json_error(&out)["error"]["kind"], "auth");
}
