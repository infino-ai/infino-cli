//! Exit codes and the shape a failure is reported in.
//!
//! Every failure maps to one [`Kind`], and each kind to one stable exit code.
//! With `--output json` the failure is written to stderr as a single JSON
//! object so an agent or script can branch on it without parsing prose.

use std::fmt;

use infino::InfinoError;
use serde::Serialize;

/// What went wrong, as a stable machine-readable kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    General,
    Usage,
    NotFound,
    Auth,
    Conflict,
    Aborted,
}

impl Kind {
    /// The process exit code for this kind. These are part of the CLI's
    /// interface: never renumber one.
    pub fn code(self) -> u8 {
        match self {
            Kind::General => 1,
            Kind::Usage => 2,
            Kind::NotFound => 3,
            Kind::Auth => 4,
            Kind::Conflict => 5,
            Kind::Aborted => 6,
        }
    }

    fn hint(self) -> Option<&'static str> {
        match self {
            Kind::General => None,
            Kind::Usage => Some("run the command with --help for usage"),
            Kind::NotFound => Some("run `infino table ls` to see the tables at this location"),
            Kind::Auth => {
                Some("check the API key (--api-key or INFINO_API_KEY) or the storage credentials")
            }
            Kind::Conflict => Some(
                "the name is already taken, or another writer won the race; pick another name or retry",
            ),
            Kind::Aborted => Some("pass --yes to skip the confirmation"),
        }
    }
}

/// An error the CLI raises itself with a known kind, such as a missing table
/// at `table rm` or a declined confirmation.
#[derive(Debug)]
pub struct CliError {
    pub kind: Kind,
    pub message: String,
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

/// Build an [`anyhow::Error`] carrying `kind`.
pub fn cli_error(kind: Kind, message: impl Into<String>) -> anyhow::Error {
    CliError {
        kind,
        message: message.into(),
    }
    .into()
}

/// Classify an error by the first cause in its chain that carries a kind.
pub fn classify(err: &anyhow::Error) -> Kind {
    for cause in err.chain() {
        if let Some(e) = cause.downcast_ref::<CliError>() {
            return e.kind;
        }
        if let Some(e) = cause.downcast_ref::<InfinoError>() {
            return engine_kind(e);
        }
    }
    Kind::General
}

fn engine_kind(e: &InfinoError) -> Kind {
    match e {
        InfinoError::NotFound(_) => Kind::NotFound,
        InfinoError::AlreadyExists(_) | InfinoError::Conflict(_) => Kind::Conflict,
        InfinoError::PermissionDenied(_) => Kind::Auth,
        // The hosted transport reports a refused key (401 or 403) as a backend
        // error with the status in the message.
        InfinoError::Backend(m)
            if m.contains("server returned 401") || m.contains("server returned 403") =>
        {
            Kind::Auth
        }
        _ => Kind::General,
    }
}

/// The JSON object written to stderr for a failure under `--output json`.
pub fn json_error(kind: Kind, message: &str) -> String {
    let mut error = serde_json::json!({ "kind": kind, "message": message });
    if let Some(hint) = kind.hint() {
        error["hint"] = hint.into();
    }
    serde_json::json!({ "error": error }).to_string()
}

/// Write `err` to stderr, as JSON or as text, and return the exit code.
pub fn report(err: &anyhow::Error, json: bool) -> u8 {
    let kind = classify(err);
    if json {
        eprintln!("{}", json_error(kind, &format!("{err:#}")));
    } else if kind == Kind::Aborted {
        eprintln!("{err}");
    } else {
        // The same text `main` returning `Err` printed before.
        eprintln!("Error: {err:?}");
    }
    kind.code()
}

/// Whether the raw arguments ask for `--output json`. Used only when clap
/// itself refuses the arguments, so a usage error can still come out as JSON.
pub fn json_requested<I: IntoIterator<Item = String>>(args: I) -> bool {
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        if arg == "--output=json" || (arg == "--output" && args.next().as_deref() == Some("json")) {
            return true;
        }
    }
    false
}

/// The message of a clap error on one line, without its `error: ` prefix.
///
/// clap puts the specifics on indented lines under the first one (the missing
/// `<TABLE>`, the `[possible values: ...]`), so the whole first paragraph is
/// kept, its detail lines joined with ", ". The usage and tips after the blank
/// line are dropped; the hint already points at `--help`.
pub fn clap_message(err: &clap::Error) -> String {
    let text = err.to_string();
    let mut lines = text
        .lines()
        .take_while(|l| !l.trim().is_empty())
        .map(str::trim);
    let first = lines.next().unwrap_or_default();
    let first = first.strip_prefix("error: ").unwrap_or(first);
    let details: Vec<&str> = lines.collect();
    if details.is_empty() {
        first.to_string()
    } else {
        format!("{first} {}", details.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context;

    use super::*;

    fn kind_of(e: InfinoError) -> Kind {
        classify(&Err::<(), _>(e).context("doing a thing").unwrap_err())
    }

    #[test]
    fn engine_errors_map_to_kinds_through_context() {
        assert_eq!(kind_of(InfinoError::NotFound("t".into())), Kind::NotFound);
        assert_eq!(
            kind_of(InfinoError::AlreadyExists("t".into())),
            Kind::Conflict
        );
        assert_eq!(kind_of(InfinoError::Conflict("cas".into())), Kind::Conflict);
        assert_eq!(
            kind_of(InfinoError::PermissionDenied("403".into())),
            Kind::Auth
        );
        assert_eq!(
            kind_of(InfinoError::Backend(
                "list_tables: server returned 401: the key was refused for this call: bad key"
                    .into()
            )),
            Kind::Auth
        );
        assert_eq!(
            kind_of(InfinoError::Backend("server returned 500: boom".into())),
            Kind::General
        );
        assert_eq!(kind_of(InfinoError::Query("bad sql".into())), Kind::General);
    }

    #[test]
    fn cli_errors_keep_their_kind_and_plain_errors_are_general() {
        let err = cli_error(Kind::Aborted, "aborted, nothing changed");
        assert_eq!(classify(&err), Kind::Aborted);
        assert_eq!(classify(&anyhow::anyhow!("whatever")), Kind::General);
    }

    #[test]
    fn exit_codes_are_stable() {
        let codes: Vec<u8> = [
            Kind::General,
            Kind::Usage,
            Kind::NotFound,
            Kind::Auth,
            Kind::Conflict,
            Kind::Aborted,
        ]
        .map(Kind::code)
        .into();
        assert_eq!(codes, [1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn json_error_has_the_documented_shape() {
        let v: serde_json::Value =
            serde_json::from_str(&json_error(Kind::NotFound, "no table `x`")).unwrap();
        assert_eq!(v["error"]["kind"], "not_found");
        assert_eq!(v["error"]["message"], "no table `x`");
        assert!(v["error"]["hint"].is_string());

        let v: serde_json::Value =
            serde_json::from_str(&json_error(Kind::General, "boom")).unwrap();
        assert_eq!(v["error"]["kind"], "general");
        assert!(v["error"].get("hint").is_none(), "general carries no hint");
    }

    #[test]
    fn json_is_detected_in_raw_args() {
        let args = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        assert!(json_requested(args("infino table ls --output json")));
        assert!(json_requested(args("infino --output=json bogus")));
        assert!(!json_requested(args("infino table ls --output csv")));
        assert!(!json_requested(args("infino query -- --output json")));
    }

    #[test]
    fn clap_messages_keep_their_details_on_one_line() {
        use clap::{Arg, Command};
        let cmd = || {
            Command::new("infino")
                .arg(Arg::new("table").value_name("TABLE").required(true))
                .arg(Arg::new("other").value_name("OTHER").required(true))
                .arg(
                    Arg::new("output")
                        .long("output")
                        .value_parser(["table", "json"]),
                )
        };
        let message = |args: &[&str]| clap_message(&cmd().try_get_matches_from(args).unwrap_err());

        assert_eq!(
            message(&["infino"]),
            "the following required arguments were not provided: <TABLE>, <OTHER>"
        );
        assert_eq!(
            message(&["infino", "t", "o", "--output", "xml"]),
            "invalid value 'xml' for '--output <output>' [possible values: table, json]"
        );
        assert_eq!(
            message(&["infino", "t", "o", "--bogus"]),
            "unexpected argument '--bogus' found"
        );
    }
}
