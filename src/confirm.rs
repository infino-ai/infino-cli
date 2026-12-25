//! Confirmation before a command that removes or replaces data.

use std::io::{self, BufRead, IsTerminal, Write};

use anyhow::Result;

use crate::errors::{Kind, cli_error};

/// Ask `question` on the terminal and proceed only on yes.
///
/// Nothing is asked with `--yes`, or when stdin or stderr is not a terminal:
/// scripts, agents and CI keep running unattended exactly as before.
pub fn confirm(question: &str, yes: bool) -> Result<()> {
    let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();
    ask(question, yes, interactive, io::stdin().lock(), io::stderr())
}

fn ask(
    question: &str,
    yes: bool,
    interactive: bool,
    mut input: impl BufRead,
    mut out: impl Write,
) -> Result<()> {
    if yes || !interactive {
        return Ok(());
    }
    write!(out, "{question} [y/N] ")?;
    out.flush()?;
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    match answer.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Ok(()),
        _ => Err(cli_error(Kind::Aborted, "aborted, nothing changed")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::classify;

    fn run(yes: bool, interactive: bool, answer: &str) -> (Result<()>, String) {
        let mut out = Vec::new();
        let result = ask("Drop `t`?", yes, interactive, answer.as_bytes(), &mut out);
        (result, String::from_utf8(out).unwrap())
    }

    #[test]
    fn yes_answers_proceed() {
        for answer in ["y\n", "Y\n", "yes\n", " YES \n"] {
            let (result, prompt) = run(false, true, answer);
            assert!(result.is_ok(), "{answer:?}");
            assert_eq!(prompt, "Drop `t`? [y/N] ");
        }
    }

    #[test]
    fn anything_else_aborts_with_the_abort_kind() {
        for answer in ["\n", "n\n", "no\n", "sure\n", ""] {
            let err = run(false, true, answer).0.unwrap_err();
            assert_eq!(classify(&err), Kind::Aborted, "{answer:?}");
            assert_eq!(err.to_string(), "aborted, nothing changed");
            assert_eq!(Kind::Aborted.code(), 6);
        }
    }

    #[test]
    fn yes_flag_skips_the_prompt() {
        let (result, prompt) = run(true, true, "n\n");
        assert!(result.is_ok());
        assert!(prompt.is_empty());
    }

    #[test]
    fn non_interactive_runs_proceed_without_asking() {
        let (result, prompt) = run(false, false, "n\n");
        assert!(result.is_ok());
        assert!(prompt.is_empty());
    }
}
