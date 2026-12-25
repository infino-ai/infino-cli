//! End-to-end tests for `login`, `logout`, `whoami` and `--profile`.
//!
//! Each test runs the built binary with `XDG_CONFIG_HOME` and `HOME` pointed at
//! a temp dir and the INFINO_* variables cleared, so the real `~/.config` is
//! never read or written. Keys are obviously fake.

use std::{
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

use serde_json::Value;
use tempfile::TempDir;

const FAKE_KEY: &str = "inf_FAKEtestkey0000abcd";

/// Run `infino` hermetically with `env` added and `stdin` piped in.
fn run(home: &Path, args: &[&str], env: &[(&str, &str)], stdin: &str) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_infino"));
    cmd.args(args)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("HOME", home)
        .env_remove("INFINO_API_KEY")
        .env_remove("INFINO_URI")
        .env_remove("INFINO_PROFILE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn infino");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn ok(out: &Output) -> String {
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "stdout: {stdout}\nstderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

fn whoami(home: &Path, args: &[&str], env: &[(&str, &str)]) -> Value {
    let mut all = vec!["whoami", "--output", "json"];
    all.extend_from_slice(args);
    serde_json::from_str(&ok(&run(home, &all, env, ""))).unwrap()
}

fn config_file(home: &Path) -> std::path::PathBuf {
    home.join("config").join("infino").join("config.toml")
}

#[test]
fn login_reads_stdin_and_writes_the_config() {
    let home = TempDir::new().unwrap();
    let out = ok(&run(
        home.path(),
        &["login", "--uri", "file://./data"],
        &[],
        &format!("{FAKE_KEY}\n"),
    ));
    assert!(out.contains("inf_…abcd"), "{out}");
    assert!(!out.contains(FAKE_KEY), "full key printed: {out}");

    let text = std::fs::read_to_string(config_file(home.path())).unwrap();
    assert!(text.contains("default_profile = \"default\""), "{text}");
    assert!(text.contains("[profiles.default]"), "{text}");
    assert!(text.contains(FAKE_KEY));
    assert!(text.contains("uri = \"file://./data\""), "{text}");
}

#[cfg(unix)]
#[test]
fn config_is_private_on_unix() {
    use std::os::unix::fs::PermissionsExt;
    let home = TempDir::new().unwrap();
    ok(&run(home.path(), &["login"], &[], FAKE_KEY));
    let file = config_file(home.path());
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&file), 0o600);
    assert_eq!(mode(file.parent().unwrap()), 0o700);
}

#[test]
fn whoami_reports_profile_source_and_masked_key() {
    let home = TempDir::new().unwrap();
    ok(&run(
        home.path(),
        &["login", "--profile", "work", "--uri", "file://./w"],
        &[],
        FAKE_KEY,
    ));
    let v = whoami(home.path(), &[], &[]);
    assert_eq!(v["profile"], "work");
    assert_eq!(v["key_source"], "profile");
    assert_eq!(v["api_key"], "inf_…abcd");
    assert_eq!(v["uri"], "file://./w");
    assert!(!v.to_string().contains(FAKE_KEY));

    let text = ok(&run(home.path(), &["whoami"], &[], ""));
    assert!(text.contains("key source: profile"), "{text}");
    assert!(!text.contains(FAKE_KEY));
}

#[test]
fn precedence_is_flag_then_env_then_profile_then_default() {
    let home = TempDir::new().unwrap();
    ok(&run(home.path(), &["login"], &[], "inf_FAKEdefaultkey1111"));
    ok(&run(
        home.path(),
        &["login", "--profile", "other"],
        &[],
        "inf_FAKEotherkey2222",
    ));
    let env = [("INFINO_API_KEY", "inf_FAKEenvkey3333")];

    // Default profile when nothing else is given.
    let v = whoami(home.path(), &[], &[]);
    assert_eq!(v["profile"], "default");
    assert_eq!(v["api_key"], "inf_…1111");
    // A selected profile beats the default, by flag or env.
    let v = whoami(home.path(), &["--profile", "other"], &[]);
    assert_eq!(v["api_key"], "inf_…2222");
    let v = whoami(home.path(), &[], &[("INFINO_PROFILE", "other")]);
    assert_eq!(v["api_key"], "inf_…2222");
    // The env var beats any profile.
    let v = whoami(home.path(), &["--profile", "other"], &env);
    assert_eq!(v["key_source"], "env");
    assert_eq!(v["api_key"], "inf_…3333");
    // The flag beats the env var.
    let v = whoami(home.path(), &["--api-key", "inf_FAKEflagkey4444"], &env);
    assert_eq!(v["key_source"], "flag");
    assert_eq!(v["api_key"], "inf_…4444");
    // --uri beats the profile's uri.
    let v = whoami(home.path(), &["--uri", "memory://"], &[]);
    assert_eq!(v["uri"], "memory://");
}

#[test]
fn logout_removes_the_profile() {
    let home = TempDir::new().unwrap();
    ok(&run(
        home.path(),
        &["login", "--profile", "work"],
        &[],
        FAKE_KEY,
    ));
    ok(&run(home.path(), &["logout", "--profile", "work"], &[], ""));
    let text = std::fs::read_to_string(config_file(home.path())).unwrap();
    assert!(!text.contains(FAKE_KEY), "{text}");
    assert!(!text.contains("work"), "{text}");
    let v = whoami(home.path(), &[], &[]);
    assert!(v["api_key"].is_null());
}

#[test]
fn unknown_profile_is_a_clear_error() {
    let home = TempDir::new().unwrap();
    let out = run(home.path(), &["whoami", "--profile", "nope"], &[], "");
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("unknown profile `nope`"), "{err}");
}

#[test]
fn login_saves_the_piped_key_not_an_exported_one() {
    let home = TempDir::new().unwrap();
    let env = [("INFINO_API_KEY", "inf_FAKEexportedkey9999")];
    ok(&run(home.path(), &["login"], &env, FAKE_KEY));
    let text = std::fs::read_to_string(config_file(home.path())).unwrap();
    assert!(text.contains(FAKE_KEY), "{text}");
    assert!(!text.contains("inf_FAKEexportedkey9999"), "{text}");
}

#[test]
fn a_broken_config_does_not_stop_a_local_run() {
    let home = TempDir::new().unwrap();
    let file = config_file(home.path());
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "default_profile = \"missing\"\n").unwrap();
    let uri = format!("file://{}", home.path().join("data").display());
    let out = ok(&run(home.path(), &["table", "ls", "--uri", &uri], &[], ""));
    assert!(out.contains("(no tables)"), "{out}");
}

#[test]
fn empty_stdin_is_refused() {
    let home = TempDir::new().unwrap();
    let out = run(home.path(), &["login"], &[], "\n");
    assert!(!out.status.success());
    assert!(!config_file(home.path()).exists());
}

#[test]
fn profile_uri_is_used_by_ordinary_commands() {
    let home = TempDir::new().unwrap();
    let data = home.path().join("data");
    let uri = format!("file://{}", data.display());
    ok(&run(home.path(), &["login", "--uri", &uri], &[], FAKE_KEY));
    // No --uri: the profile supplies it.
    let out = ok(&run(home.path(), &["table", "ls"], &[], ""));
    assert!(out.contains("(no tables)"), "{out}");
}
